//! Review finding M1 (LIC3, 2026-11-11): a schema whose entries all share one value array of
//! the longest names must not make [`ApiSetMap::from_namespace`] allocate without bound. A few
//! hundred KB of guest-written `apisetschema.dll` used to decode to about 1 GiB; the reader now
//! stops at its total limits. This binary counts every allocation (its only test, so nothing else
//! allocates beside it).

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use vmmate_pe::Error;
use vmmate_pe::apiset::{ApiSetMap, MAX_DECODED, MAX_ENTRIES, MAX_NAME, MAX_VALUES, VERSION};

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

impl Counting {
    fn grow(n: usize) {
        let now = LIVE.fetch_add(n, Relaxed) + n;
        PEAK.fetch_max(now, Relaxed);
    }
}

// SAFETY: forwards every call to the system allocator unchanged and only counts sizes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        Self::grow(l.size());
        // SAFETY: the caller's contract for `alloc` is passed through.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), Relaxed);
        // SAFETY: `p` came from `System` with layout `l`.
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        Self::grow(new);
        LIVE.fetch_sub(l.size(), Relaxed);
        // SAFETY: the caller's contract for `realloc` is passed through.
        unsafe { System.realloc(p, l, new) }
    }
}

#[global_allocator]
static A: Counting = Counting;

/// A version 6 namespace of `MAX_ENTRIES` entries that all name one string of `MAX_NAME`
/// characters and all point at one array of `MAX_VALUES` values, each value naming that string
/// as host and target.
fn shared_values_namespace() -> Vec<u8> {
    let entry_off = 28;
    let value_off = entry_off + MAX_ENTRIES * 24;
    let name_off = value_off + MAX_VALUES * 20;
    let name_len = (MAX_NAME * 2) as u32;
    let mut b = vec![0u8; name_off];
    let w = |b: &mut [u8], at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    for i in 0..MAX_ENTRIES {
        let e = entry_off + i * 24;
        w(&mut b, e + 4, name_off as u32);
        w(&mut b, e + 8, name_len);
        w(&mut b, e + 12, name_len);
        w(&mut b, e + 16, value_off as u32);
        w(&mut b, e + 20, MAX_VALUES as u32);
    }
    for j in 0..MAX_VALUES {
        let v = value_off + j * 20;
        for (k, x) in [
            (4, name_off as u32),
            (8, name_len),
            (12, name_off as u32),
            (16, name_len),
        ] {
            w(&mut b, v + k, x);
        }
    }
    b.extend(std::iter::repeat_n([b'a', 0], MAX_NAME).flatten());
    for (k, x) in [
        (0, VERSION),
        (4, b.len() as u32),
        (12, MAX_ENTRIES as u32),
        (16, 28),
    ] {
        w(&mut b, k, x);
    }
    b
}

#[test]
fn shared_value_arrays_stop_at_the_total_limits() {
    let ns = shared_values_namespace();
    assert!(
        ns.len() < 512 << 10,
        "the crafted schema is {} bytes",
        ns.len()
    );
    let unbounded = MAX_ENTRIES * (1 + 2 * MAX_VALUES) * MAX_NAME;
    assert!(unbounded >= 1 << 30, "{unbounded}");
    let base = LIVE.load(Relaxed);
    PEAK.store(base, Relaxed);
    let r = ApiSetMap::from_namespace(&ns);
    let peak = PEAK.load(Relaxed) - base;
    assert!(matches!(r, Err(Error::Limit(_))), "{r:?}");
    drop(r);
    // the decoded names, plus the entry and host-override vectors around them
    let bound = 4 * MAX_DECODED;
    assert!(peak <= bound, "peak {peak} bytes > {bound}");
    eprintln!(
        "crafted schema {} bytes: peak {peak} bytes (bound {bound})",
        ns.len()
    );
}
