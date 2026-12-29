// J3: large regions a heap released come back for its next large block of about the
// same size, read as zero like fresh pages, and go when the heap compacts or dies.

mod common;

use std::ptr::null_mut;
use std::sync::Mutex;

use vmmate_heap::heap;
use vmmate_heap::lcache;
use vmmate_heap::*;

/// The cache's budget and counters are process-wide: these tests run one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

const MIB: usize = 1 << 20;

fn new_heap(flags: u32) -> *mut u8 {
    common::init();
    let h = heap::create(flags, null_mut(), 0, 0, 0);
    assert!(!h.is_null());
    h
}

fn a(h: *mut u8, f: u32, n: usize) -> *mut u8 {
    heap::alloc(h, f, n).unwrap_or_else(|s| panic!("alloc {n}: {s:#x}"))
}

fn zero(p: *const u8, n: usize) -> bool {
    // SAFETY: p has n bytes.
    unsafe { std::slice::from_raw_parts(p, n) }
        .iter()
        .all(|&b| b == 0)
}

fn dirty(p: *mut u8, n: usize) {
    // SAFETY: p has n bytes.
    unsafe { std::ptr::write_bytes(p, 0xa5, n) };
}

fn held() -> usize {
    lcache::stats()[3]
}

#[test]
fn a_released_region_comes_back_zeroed() {
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let h = new_heap(0);
    let before = held();
    let p = a(h, 0, 2 * MIB);
    dirty(p, 2 * MIB);
    assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
    assert!(held() > before, "kept");
    assert_eq!(
        heap::size(h, 0, p),
        Err(STATUS_INVALID_PARAMETER),
        "no longer a block"
    );
    assert_eq!(
        heap::free(h, 0, p),
        STATUS_INVALID_PARAMETER,
        "a double free still fails"
    );

    let hits = lcache::stats()[0];
    let q = a(h, 0, 2 * MIB - 4096);
    assert_eq!(q, p, "the same region");
    assert_eq!(lcache::stats()[0], hits + 1);
    assert!(zero(q, 2 * MIB - 4096), "reads as zero like fresh pages");
    assert_eq!(held(), before);

    // grow in place into the reservation: still zero past the old size
    assert_eq!(
        // SAFETY: q is a live block of h.
        unsafe { heap::realloc(h, HEAP_REALLOC_IN_PLACE_ONLY, q, 2 * MIB) },
        Ok(q)
    );
    assert!(zero(q, 2 * MIB));

    // shrink after a full write, free: the next owner sees zero over the whole old size
    dirty(q, 2 * MIB);
    assert_eq!(
        // SAFETY: as above.
        unsafe { heap::realloc(h, HEAP_REALLOC_IN_PLACE_ONLY, q, MIB + 64) },
        Ok(q)
    );
    assert_eq!(heap::free(h, 0, q), STATUS_SUCCESS);
    let r = a(h, 0, 2 * MIB);
    assert_eq!(r, p);
    assert!(
        zero(r, 2 * MIB),
        "the high-water mark covers bytes written before the shrink"
    );
    assert_eq!(heap::free(h, 0, r), STATUS_SUCCESS);

    // HeapCompact gives every kept region back
    assert!(held() > before);
    heap::compact(h, 0);
    assert_eq!(held(), before);
    heap::destroy(h);
}

#[test]
fn fit_switch_debug_heaps_and_destroy() {
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let before = held();
    let h = new_heap(0);
    // more than a quarter too big: not reused
    let p = a(h, 0, 4 * MIB);
    assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
    let q = a(h, 0, 2 * MIB);
    assert_ne!(q, p);
    assert_eq!(heap::free(h, 0, q), STATUS_SUCCESS);
    // HEAP_ZERO_MEMORY asks for nothing more than the zero a reuse already gives
    let z = a(h, HEAP_ZERO_MEMORY, 2 * MIB);
    assert_eq!(z, q);
    assert!(zero(z, 2 * MIB));
    assert_eq!(heap::free(h, 0, z), STATUS_SUCCESS);
    // HeapDestroy releases what the heap kept
    heap::destroy(h);
    assert_eq!(held(), before);

    // switch off: nothing new is kept
    capi::vmmate_heap_set_lcache(0);
    let h = new_heap(0);
    let p = a(h, 0, 2 * MIB);
    assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
    assert_eq!(held(), before);
    assert_ne!(a(h, 0, 2 * MIB), p);
    capi::vmmate_heap_set_lcache(1);
    heap::destroy(h);

    // heaps that check freed blocks never keep one
    // (only the global flags enable checking, as in Wine)
    let h = heap::create(0, null_mut(), 0, 0, FLG_HEAP_ENABLE_FREE_CHECK);
    assert!(!h.is_null());
    // SAFETY: our heap header.
    let f = unsafe { (*(h as *const heap::Heap)).win.flags };
    assert_ne!(f & HEAP_FREE_CHECKING_ENABLED, 0);
    let p = a(h, 0, 2 * MIB);
    assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
    assert_eq!(held(), before);
    heap::destroy(h);
}

#[test]
fn idle_regions_are_released() {
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let before = held();
    let h = new_heap(0);
    let p = a(h, 0, 2 * MIB);
    assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
    assert!(held() > before);
    // large blocks of another size come and go: the kept region ages out
    for _ in 0..lcache::IDLE {
        let q = a(h, 0, 8 * MIB);
        assert_eq!(heap::free(h, 0, q), STATUS_SUCCESS);
    }
    let q = a(h, 0, 2 * MIB);
    assert_ne!(q, p, "released after IDLE large events");
    heap::destroy(h);
    assert_eq!(held(), before);
}
