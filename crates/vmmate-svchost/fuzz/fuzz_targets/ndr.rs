#![no_main]

// The ndr body under a counting allocator: no single allocation may exceed a fixed multiple
// of the input (a length from the wire must be checked before anything is allocated).
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Largest;

static LARGEST: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards to the system allocator unchanged and only records the largest size.
unsafe impl GlobalAlloc for Largest {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        LARGEST.fetch_max(l.size(), Ordering::Relaxed);
        // SAFETY: the caller's layout contract is passed through.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: p came from System.alloc/realloc with this layout.
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        LARGEST.fetch_max(n, Ordering::Relaxed);
        // SAFETY: the caller's layout contract is passed through.
        unsafe { System.realloc(p, l, n) }
    }
}

#[global_allocator]
static ALLOC: Largest = Largest;

#[allow(dead_code, reason = "each target uses part of the shared body source")]
mod body {
    include!("../../tests/fuzz_bodies/common.rs");
    include!("../../tests/fuzz_bodies/ndr.rs");
}

libfuzzer_sys::fuzz_target!(
    init: {
        // trace on, into a sink that drops it: the log formatting runs on fuzzed data too
        vmmate_svchost::log::init(Some("+mvsvchost"), |_| {});
    },
    |data: &[u8]| {
        LARGEST.store(0, Ordering::Relaxed);
        body::run(data);
        let cap = 8 * data.len() + 4096;
        let largest = LARGEST.load(Ordering::Relaxed);
        assert!(
            largest <= cap,
            "allocation of {largest} bytes for a {}-byte input",
            data.len()
        );
    }
);
