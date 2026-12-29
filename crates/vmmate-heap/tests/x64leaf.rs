// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-heap/LICENSE)
//! The x64 leaves (tcache::x64) against the Rust fast paths: same blocks, same bins, same misses,
//! and the register contract checked on every call (vmh_check fills every register the contract
//! keeps with a sentinel and reports the ones that changed).
#![cfg(target_arch = "aarch64")]

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use vmmate_heap::tcache::x64;
use vmmate_heap::{
    FLG_HEAP_ENABLE_FREE_CHECK, FLG_HEAP_ENABLE_TAIL_CHECK, HEAP_GROWABLE, HEAP_NO_SERIALIZE,
    HEAP_ZERO_MEMORY, STATUS_SUCCESS, class, heap, radix, tcache,
};

#[cfg(target_vendor = "apple")]
macro_rules! name {
    ($n:literal) => {
        concat!("_", $n)
    };
}
#[cfg(not(target_vendor = "apple"))]
macro_rules! name {
    ($n:literal) => {
        $n
    };
}

// vmh_check(leaf, args = [x0, x1, x2, x17], out = [x9, x10, gpr mask, vector mask])
core::arch::global_asm!(
    ".text",
    ".p2align 4",
    concat!(".globl ", name!("vmh_check")),
    concat!(name!("vmh_check"), ":"),
    "sub sp, sp, #192",
    "stp x29, x30, [sp, #0]",
    "stp x19, x20, [sp, #16]",
    "stp x21, x22, [sp, #32]",
    "stp x23, x24, [sp, #48]",
    "stp x25, x26, [sp, #64]",
    "stp x27, x28, [sp, #80]",
    "stp d8, d9, [sp, #96]",
    "stp d10, d11, [sp, #112]",
    "stp d12, d13, [sp, #128]",
    "stp d14, d15, [sp, #144]",
    "stp x1, x2, [sp, #160]",
    "mov x16, x0",
    "mov x3, sp",
    "stp x18, x3, [sp, #176]",
    ".irp r, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31",
    "movi v\\r\\().16b, #(0x40 + \\r)",
    ".endr",
    ".irp r, 3,4,5,6,7,8,13,14,15,19,20,21,22,23,24,25,26,27,28,29",
    "movz x\\r, #(0x5a00 + \\r)",
    ".endr",
    "ldr x17, [x1, #24]",
    "ldr x0, [x1, #0]",
    "ldr x2, [x1, #16]",
    "ldr x1, [x1, #8]",
    "blr x16",
    "ldr x11, [sp, #168]",
    "str x9, [x11]",
    "str x10, [x11, #8]",
    "mov x9, #0",
    // x3-x5 first (x3 holds the out pointer from here on): bits 3-5
    "movz x11, #0x5a03",
    "cmp x3, x11",
    "cset x11, ne",
    "orr x9, x9, x11, lsl #3",
    "movz x11, #0x5a04",
    "cmp x4, x11",
    "cset x11, ne",
    "orr x9, x9, x11, lsl #4",
    "movz x11, #0x5a05",
    "cmp x5, x11",
    "cset x11, ne",
    "orr x9, x9, x11, lsl #5",
    "ldr x3, [sp, #168]",
    "str x9, [x3, #16]",
    "mov x9, #0",
    ".irp r, 6,7,8,13,14,15,19,20,21,22,23,24,25,26,27,28,29",
    "movz x4, #(0x5a00 + \\r)",
    "cmp x\\r, x4",
    "cset x5, ne",
    "orr x9, x9, x5, lsl #\\r",
    ".endr",
    "ldr x4, [sp, #160]",
    "ldr x5, [x4]",
    "cmp x0, x5",
    "cset x5, ne",
    "orr x9, x9, x5",
    "ldr x5, [x4, #8]",
    "cmp x1, x5",
    "cset x5, ne",
    "orr x9, x9, x5, lsl #1",
    "ldr x5, [x4, #16]",
    "cmp x2, x5",
    "cset x5, ne",
    "orr x9, x9, x5, lsl #2",
    // x18 and sp: bits 18 and 31
    "ldp x4, x5, [sp, #176]",
    "cmp x18, x4",
    "cset x4, ne",
    "orr x9, x9, x4, lsl #18",
    "mov x4, sp",
    "cmp x4, x5",
    "cset x4, ne",
    "orr x9, x9, x4, lsl #31",
    "mov x10, #0",
    "mov x12, #0x0101010101010101",
    ".irp r, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31",
    "umov x4, v\\r\\().d[0]",
    "umov x5, v\\r\\().d[1]",
    "movz x11, #(0x40 + \\r)",
    "mul x11, x11, x12",
    "cmp x4, x11",
    "ccmp x5, x11, #0, eq",
    "cset x4, ne",
    "orr x10, x10, x4, lsl #\\r",
    ".endr",
    "ldr x11, [x3, #16]",
    "orr x9, x9, x11",
    "str x9, [x3, #16]",
    "str x10, [x3, #24]",
    "ldp x29, x30, [sp, #0]",
    "ldp x19, x20, [sp, #16]",
    "ldp x21, x22, [sp, #32]",
    "ldp x23, x24, [sp, #48]",
    "ldp x25, x26, [sp, #64]",
    "ldp x27, x28, [sp, #80]",
    "ldp d8, d9, [sp, #96]",
    "ldp d10, d11, [sp, #112]",
    "ldp d12, d13, [sp, #128]",
    "ldp d14, d15, [sp, #144]",
    "add sp, sp, #192",
    "ret",
);

unsafe extern "C" {
    fn vmh_check(leaf: usize, args: *const u64, out: *mut u64);
}

/// The tests destroy heaps, which moves EPOCH for every thread: one at a time, so the workload
/// comparison sees no other test's destroy.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

static HITS: AtomicUsize = AtomicUsize::new(0);
static MISSES: AtomicUsize = AtomicUsize::new(0);

/// The leaf's result for (x0, x1, x2) with TCache slot value `tc`: Some(x9) on a hit.
fn call_tc(leaf: usize, h: *mut u8, flags: u32, x2: usize, tc: usize) -> Option<usize> {
    let args = [h as u64, flags as u64, x2 as u64, tc as u64];
    let mut out = [0u64; 4];
    // SAFETY: vmh_check keeps the AAPCS contract; the leaf only touches the heap's own memory.
    unsafe { vmh_check(leaf, args.as_ptr(), out.as_mut_ptr()) };
    // x3-x5 (bits 3-5) may change on a hit only
    let kept = if out[1] == 1 { out[2] & !0x38 } else { out[2] };
    assert_eq!(
        kept, 0,
        "kept GPRs changed: mask {:#x} (x10 = {})",
        out[2], out[1]
    );
    assert_eq!(out[3], 0, "vector registers changed: mask {:#x}", out[3]);
    match out[1] {
        1 => {
            HITS.fetch_add(1, Ordering::Relaxed);
            Some(out[0] as usize)
        }
        0 => {
            MISSES.fetch_add(1, Ordering::Relaxed);
            None
        }
        v => panic!("x10 = {v}"),
    }
}

fn leaf_alloc(h: *mut u8, flags: u32, size: usize) -> Option<*mut u8> {
    call_tc(x64::leaves().0, h, flags, size, x64::slot_value()).map(|p| p as *mut u8)
}

fn leaf_free(h: *mut u8, p: *mut u8) -> bool {
    match call_tc(x64::leaves().1, h, 0, p as usize, x64::slot_value()) {
        Some(1) => true,
        None => false,
        Some(v) => panic!("free hit returned {v}"),
    }
}

/// HeapAlloc as the x64 binding does it: the leaf, else the ordinary call.
fn alloc(h: *mut u8, flags: u32, size: usize) -> *mut u8 {
    leaf_alloc(h, flags, size).unwrap_or_else(|| heap::alloc(h, flags, size).unwrap())
}

fn free(h: *mut u8, p: *mut u8) {
    if !leaf_free(h, p) {
        assert_eq!(heap::free(h, 0, p), 0);
    }
}

fn new_heap() -> *mut u8 {
    common::init();
    let h = heap::create(HEAP_GROWABLE, std::ptr::null_mut(), 0, 0, 0);
    assert!(!h.is_null());
    h
}

const SIZES: [usize; 22] = [
    0, 1, 8, 15, 16, 17, 100, 128, 255, 256, 257, 300, 512, 1000, 1024, 2000, 4096, 5000, 8192,
    12000, 16000, 16384,
];

/// Warm a size class past the 0x11 LFH activation threshold so subsequent allocations use the
/// LFH slab + tcache fast path.
fn warm_class(h: *mut u8, n: usize) {
    let ps: Vec<_> = (0..18).map(|_| heap::alloc(h, 0, n).unwrap()).collect();
    for p in ps {
        assert_eq!(heap::free(h, 0, p), 0);
    }
}

#[test]
fn pop_and_push_match_the_rust_bins() {
    let _g = serial();
    let h = new_heap();
    for &n in &SIZES {
        warm_class(h, n);
        // Rust frees a: the leaf's pop must hand back a, with the metadata heap::size reads
        let a = heap::alloc(h, 0, n).unwrap();
        assert_eq!(heap::free(h, 0, a), 0);
        let p = leaf_alloc(h, 0, n).unwrap_or_else(|| panic!("alloc {n} missed"));
        assert_eq!(p, a, "size {n}");
        assert_eq!(heap::size(h, 0, p), Ok(n));
        assert!(heap::validate(h, 0, p));
        // the leaf frees p: Rust's next alloc of the class must be p again
        assert!(leaf_free(h, p), "free {n} missed");
        assert!(!heap::validate(h, 0, p));
        let q = heap::alloc(h, 0, n).unwrap();
        assert_eq!(q, p, "size {n}");
        assert_eq!(heap::free(h, 0, q), 0);
    }
    assert!(vmmate_heap::walk::validate_heap(heap::heap_ref(h).unwrap()));
    heap::destroy(h);
}

#[test]
fn zeroing_and_flags() {
    let _g = serial();
    let h = new_heap();
    for n in [1usize, 24, 100, 249, 256] {
        warm_class(h, n);
        let a = heap::alloc(h, 0, n).unwrap();
        // SAFETY: a live block of class_size >= n bytes.
        unsafe { a.write_bytes(0xaa, n) };
        assert_eq!(heap::free(h, 0, a), 0);
        let p = leaf_alloc(h, HEAP_ZERO_MEMORY, n).unwrap();
        assert_eq!(p, a);
        assert!(
            // SAFETY: as above.
            unsafe { std::slice::from_raw_parts(p, n) }
                .iter()
                .all(|&b| b == 0),
            "size {n}"
        );
        assert_eq!(heap::free(h, 0, p), 0);
    }
    // zeroing above 256 bytes, user flags and user info, sizes above the classes: misses
    warm_class(h, 300);
    let a = heap::alloc(h, 0, 300).unwrap();
    assert_eq!(heap::free(h, 0, a), 0);
    assert!(leaf_alloc(h, HEAP_ZERO_MEMORY, 300).is_none());
    assert!(leaf_alloc(h, 0x100, 300).is_none());
    assert!(leaf_alloc(h, 0x200, 300).is_none());
    assert!(leaf_alloc(h, 0, 16385).is_none());
    assert!(leaf_alloc(h, 0, usize::MAX).is_none());
    // HEAP_NO_SERIALIZE and HEAP_GENERATE_EXCEPTIONS are served
    assert_eq!(leaf_alloc(h, 0x5, 300), Some(a));
    assert_eq!(heap::free(h, 0, a), 0);
    heap::destroy(h);
}

#[test]
fn no_cache_dead_slot_and_foreign_handles_miss() {
    let _g = serial();
    let h = new_heap();
    let a = heap::alloc(h, 0, 64).unwrap();
    assert_eq!(heap::free(h, 0, a), 0);
    let (la, lf) = x64::leaves();
    for tc in [0usize, 1] {
        assert!(call_tc(la, h, 0, 64, tc).is_none());
        assert!(call_tc(lf, h, 0, a as usize, tc).is_none());
    }
    // a handle no way holds (another heap, garbage)
    let other = new_heap();
    assert!(leaf_alloc(other, 0, 64).is_none());
    assert!(leaf_alloc(0x1234 as *mut u8, 0, 64).is_none());
    assert!(leaf_alloc(std::ptr::null_mut(), 0, 64).is_none());
    heap::destroy(other);
    heap::destroy(h);
}

#[test]
fn heap_lock_compact_and_destroy_miss_until_rebound() {
    let _g = serial();
    let h = new_heap();
    warm_class(h, 64);
    let a = heap::alloc(h, 0, 64).unwrap();
    assert_eq!(heap::free(h, 0, a), 0);
    assert!(heap::lock(h));
    assert!(leaf_alloc(h, 0, 64).is_none());
    assert!(heap::unlock(h));
    let p = leaf_alloc(h, 0, 64).unwrap();
    // another thread's HeapLock makes the free a miss too
    let hh = h as usize;
    let (tx, rx) = std::sync::mpsc::channel();
    let (tx2, rx2) = std::sync::mpsc::channel::<()>();
    let t = std::thread::spawn(move || {
        assert!(heap::lock(hh as *mut u8));
        tx.send(()).unwrap();
        rx2.recv().unwrap();
        assert!(heap::unlock(hh as *mut u8));
    });
    rx.recv().unwrap();
    assert!(!leaf_free(h, p));
    tx2.send(()).unwrap();
    t.join().unwrap();
    assert!(leaf_free(h, p));
    // HeapCompact on another thread: this thread's way flushes on its next (Rust) use
    std::thread::spawn(move || heap::compact(hh as *mut u8, 0))
        .join()
        .unwrap();
    assert!(leaf_alloc(h, 0, 64).is_none());
    let b = heap::alloc(h, 0, 64).unwrap();
    assert_eq!(heap::free(h, 0, b), 0);
    assert!(leaf_alloc(h, 0, 64).is_some_and(|q| q == b));
    assert_eq!(heap::free(h, 0, b), 0);
    // a destroy anywhere moves EPOCH: misses until the slow path stamps the way again
    heap::destroy(new_heap());
    assert!(leaf_alloc(h, 0, 64).is_none());
    let c = heap::alloc(h, 0, 64).unwrap();
    assert_eq!(heap::free(h, 0, c), 0);
    assert_eq!(leaf_alloc(h, 0, 64), Some(c));
    assert_eq!(heap::free(h, 0, c), 0);
    heap::destroy(h);
}

#[test]
fn bad_frees_miss() {
    let _g = serial();
    let h = new_heap();
    warm_class(h, 64);
    let p = heap::alloc(h, 0, 64).unwrap();
    let big = heap::alloc(h, 0, 100_000).unwrap();
    let large = heap::alloc(h, 0, 2 << 20).unwrap();
    let other = new_heap();
    let q = heap::alloc(other, 0, 64).unwrap();
    // bind the way
    let w = heap::alloc(h, 0, 64).unwrap();
    assert_eq!(heap::free(h, 0, w), 0);
    for bad in [
        std::ptr::null_mut(),
        p.wrapping_add(8),
        p.wrapping_add(16),
        p.wrapping_sub(16),
        big,
        large,
        q,
        0x10 as *mut u8,
        usize::MAX as *mut u8,
        (1usize << 48) as *mut u8,
        &h as *const _ as *mut u8,
    ] {
        assert!(!leaf_free(h, bad), "{bad:p}");
    }
    // a double free: the second is a miss, and the ordinary call reports it
    assert!(leaf_free(h, p));
    assert!(!leaf_free(h, p));
    assert_ne!(heap::free(h, 0, p), 0);
    assert_eq!(heap::free(h, 0, big), 0);
    assert_eq!(heap::free(h, 0, large), 0);
    assert!(vmmate_heap::walk::validate_heap(heap::heap_ref(h).unwrap()));
    heap::destroy(other);
    heap::destroy(h);
}

/// Deterministic address/placement signature for a live block, independent of OS `mmap` base
/// addresses and `Segment::find`'s 256 KiB alignment skew across runs:
/// - Subheap #0 blocks keep the exact byte offset from the heap handle `h` (`p - h`).
/// - Secondary Subheap blocks record their subheap's first-use index and exact offset from that
///   subheap's reservation base (`p - sub.base`).
/// - LFH slab blocks record:
///   - `class`: the exact size class `c = class_of(n)`.
///   - `slab_off`: the exact byte offset within the slab (`p & (slab_bytes(c) - 1)`), which pins
///     `first_off(c) + slot * class_size(c)` (exact slot index and slab alignment).
///   - `active_slab`: an ID assigned whenever a slab transitions `0 -> 1` live blocks and evicted
///     when it drops back to `0` live blocks, proving both runs hand back co-located blocks from
///     the same live slab without false collisions when an emptied slab's address is later reused
///     differently under OS `mmap` placement / `Segment::find` 256 KiB alignment skew.
///
/// Because none of these fields depend on `seg.base % 256 KiB`, `align_256k_phase` is unnecessary.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BlockLoc {
    Sub0(usize),
    SubN {
        sub: usize,
        off: usize,
    },
    Slab {
        active_slab: usize,
        slab_off: usize,
        class: usize,
    },
}

type SlabKey = (usize, usize);

struct LocTracker {
    sub0_owners: Vec<usize>,
    subheap_magic: usize,
    sub_ids: std::collections::HashMap<(usize, usize), usize>,
    /// Live slab tracker: `(hi, slab_base) -> (live_count, active_slab_id)`.
    active_slabs: std::collections::HashMap<SlabKey, (usize, usize)>,
    next_active_slab: usize,
}

impl LocTracker {
    fn new(heaps: &[*mut u8]) -> Self {
        let sub0_owners: Vec<usize> = heaps.iter().map(|&h| radix::lookup(h as usize)).collect();
        let o0 = sub0_owners[0];
        assert_ne!(o0, 0);
        // SAFETY: `o0` is a live `Subheap` header whose offset-0 word is `SUBHEAP_MAGIC ^ o0`.
        let subheap_magic = unsafe { *(o0 as *const usize) } ^ o0;
        Self {
            sub0_owners,
            subheap_magic,
            sub_ids: std::collections::HashMap::new(),
            active_slabs: std::collections::HashMap::new(),
            next_active_slab: 0,
        }
    }

    /// Record a freshly allocated block, returning its deterministic placement signature and an
    /// optional `(hi, slab_base)` key to pass to [`Self::release`] when this block is freed.
    fn record(
        &mut self,
        hi: usize,
        h: *mut u8,
        n: usize,
        p: *mut u8,
    ) -> (BlockLoc, Option<SlabKey>) {
        let pa = p as usize;
        let owner = radix::lookup(pa);
        assert_ne!(owner, 0, "live block {p:p} missing from radix");
        // SAFETY: radix owners are live Subheap/Segment/Large headers starting with `MAGIC ^ owner`.
        let magic = unsafe { *(owner as *const usize) } ^ owner;
        if owner == self.sub0_owners[hi] {
            (BlockLoc::Sub0(pa.wrapping_sub(h as usize)), None)
        } else if magic == self.subheap_magic {
            let next_sub = self.sub_ids.len();
            let sub = *self.sub_ids.entry((hi, owner)).or_insert(next_sub);
            (
                BlockLoc::SubN {
                    sub,
                    off: pa.wrapping_sub(owner),
                },
                None,
            )
        } else {
            assert!(n <= class::SMALL_MAX, "non-subheap block of size {n}");
            let c = class::class_of(n);
            let sb = class::slab_bytes(c);
            let slab_base = pa & !(sb - 1);
            let slab_off = pa & (sb - 1);
            let first = class::first_off(c);
            assert!(
                slab_off >= first && (slab_off - first).is_multiple_of(class::class_size(c)),
                "invalid slab offset {slab_off:#x} for class {c}"
            );
            let key = (hi, slab_base);
            let entry = self.active_slabs.entry(key).or_insert_with(|| {
                let id = self.next_active_slab;
                self.next_active_slab += 1;
                (0, id)
            });
            entry.0 += 1;
            let active_slab = entry.1;
            (
                BlockLoc::Slab {
                    active_slab,
                    slab_off,
                    class: c,
                },
                Some(key),
            )
        }
    }

    fn release(&mut self, slab_key: Option<SlabKey>) {
        if let Some(key) = slab_key {
            let e = self.active_slabs.get_mut(&key).expect("tracked live slab");
            e.0 -= 1;
            if e.0 == 0 {
                self.active_slabs.remove(&key);
            }
        }
    }
}

/// The same seeded workload on a fresh heap and thread, through Rust alone and through the
/// leaves with the ordinary call on a miss: the same blocks (exact Subheap offsets and exact
/// Slab placement + class), the same cached BIG bytes.
fn workload(leaves: bool, seed: u32, ops: usize) -> (Vec<BlockLoc>, usize) {
    let h = new_heap();
    let mut tracker = LocTracker::new(&[h]);
    let mut live: Vec<(*mut u8, Option<SlabKey>)> = vec![(std::ptr::null_mut(), None); 512];
    let mut s = seed;
    let mut rnd = || {
        s = s.wrapping_mul(1_103_515_245).wrapping_add(12345);
        (s >> 8) as usize
    };
    let mut trace = Vec::with_capacity(ops);
    for _ in 0..ops {
        let k = rnd() % live.len();
        if !live[k].0.is_null() {
            let (q, key) = live[k];
            tracker.release(key);
            if leaves {
                free(h, q);
            } else {
                assert_eq!(heap::free(h, 0, q), 0);
            }
            live[k] = (std::ptr::null_mut(), None);
            continue;
        }
        let r = rnd();
        let n = match r % 4 {
            0 => r % 64,
            1 => r % 300,
            2 => 256 + r % 4096,
            _ => r % 16500,
        };
        let f = if r % 7 == 0 { HEAP_ZERO_MEMORY } else { 0 };
        let p = if leaves {
            alloc(h, f, n)
        } else {
            heap::alloc(h, f, n).unwrap()
        };
        assert_eq!(heap::size(h, 0, p), Ok(n));
        if f != 0 {
            assert!(
                // SAFETY: a live block of n bytes.
                unsafe { std::slice::from_raw_parts(p, n) }
                    .iter()
                    .all(|&b| b == 0)
            );
        }
        // SAFETY: as above.
        unsafe { p.write_bytes(0x5c, n) };
        let (loc, key) = tracker.record(0, h, n, p);
        trace.push(loc);
        live[k] = (p, key);
    }
    let big = tcache::probe().1;
    for (p, _) in live.into_iter().filter(|(p, _)| !p.is_null()) {
        assert_eq!(heap::free(h, 0, p), 0);
    }
    assert!(vmmate_heap::walk::validate_heap(heap::heap_ref(h).unwrap()));
    heap::destroy(h);
    (trace, big)
}

#[test]
fn workload_matches_rust() {
    let _g = serial();
    for seed in [1u32, 7, 1234] {
        // one thread for both runs: the same slab affinity, so the same slabs
        let h0 = HITS.load(Ordering::Relaxed);
        let (rust, leaf) = std::thread::spawn(move || {
            let rust = workload(false, seed, 40_000);
            (rust, workload(true, seed, 40_000))
        })
        .join()
        .unwrap();
        assert!(
            HITS.load(Ordering::Relaxed) - h0 > 20_000,
            "the leaves hardly hit"
        );
        assert_eq!(rust.1, leaf.1, "seed {seed}: cached BIG bytes");
        assert_eq!(rust.0.len(), leaf.0.len());
        let first = rust.0.iter().zip(&leaf.0).position(|(a, b)| a != b);
        assert_eq!(first, None, "seed {seed}: first differing block");
    }
}

#[test]
fn racing_double_frees_have_one_winner() {
    let _g = serial();
    let h = new_heap() as usize;
    for _ in 0..2000 {
        let p = heap::alloc(h as *mut u8, 0, 48).unwrap() as usize;
        let wins = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| {
                    // bind this thread's way first
                    let w = heap::alloc(h as *mut u8, 0, 48).unwrap();
                    assert_eq!(heap::free(h as *mut u8, 0, w), 0);
                    if leaf_free(h as *mut u8, p as *mut u8)
                        || heap::free(h as *mut u8, 0, p as *mut u8) == 0
                    {
                        wins.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        assert_eq!(wins.load(Ordering::Relaxed), 1);
    }
    assert!(vmmate_heap::walk::validate_heap(
        heap::heap_ref(h as *mut u8).unwrap()
    ));
    heap::destroy(h as *mut u8);
}

#[test]
fn abi_version_is_pinned() {
    let _g = serial();
    // a change to the leaves or to what they read bumps ABI_VERSION, and this test with it
    assert_eq!(x64::ABI_VERSION, 1);
    let (a, f) = x64::leaves();
    assert!(a != 0 && f != 0 && a != f);
}

#[test]
fn every_size_classes_like_rust() {
    let _g = serial();
    let h = new_heap();
    for c in 0..vmmate_heap::class::NCLASS {
        warm_class(h, vmmate_heap::class::class_size(c));
    }
    for n in 0..=16384usize {
        let a = heap::alloc(h, 0, n).unwrap();
        assert_eq!(heap::free(h, 0, a), 0);
        assert_eq!(leaf_alloc(h, 0, n), Some(a), "size {n}");
        assert_eq!(heap::size(h, 0, a), Ok(n));
        assert!(leaf_free(h, a), "size {n}");
    }
    heap::destroy(h);
}

#[test]
fn heap_zero_memory_flag_and_full_bins() {
    let _g = serial();
    common::init();
    let h = heap::create(
        HEAP_GROWABLE | HEAP_ZERO_MEMORY,
        std::ptr::null_mut(),
        0,
        0,
        0,
    );
    if h.is_null() {
        return;
    }
    warm_class(h, 200);
    let a = heap::alloc(h, 0, 200).unwrap();
    // SAFETY: a live block of 200 bytes.
    unsafe { a.write_bytes(0xaa, 200) };
    assert_eq!(heap::free(h, 0, a), 0);
    let p = leaf_alloc(h, 0, 200).unwrap();
    assert!(
        // SAFETY: as above.
        unsafe { std::slice::from_raw_parts(p, 200) }
            .iter()
            .all(|&b| b == 0)
    );
    assert_eq!(heap::free(h, 0, p), 0);
    heap::destroy(h);
    // a full bin (64 blocks of a small class): the next free is a miss, and Rust flushes half
    let h = new_heap();
    warm_class(h, 32);
    let v: Vec<_> = (0..65).map(|_| heap::alloc(h, 0, 32).unwrap()).collect();
    let mut hits = 0;
    for &p in &v {
        if leaf_free(h, p) {
            hits += 1;
        } else {
            assert_eq!(heap::free(h, 0, p), 0);
        }
    }
    assert!(hits >= 63, "{hits}");
    assert!(vmmate_heap::walk::validate_heap(heap::heap_ref(h).unwrap()));
    heap::destroy(h);
}

/// Several heaps at once on one thread: the non-MRU way scan, eviction, and the BIG budget across
/// ways (one heap's full BIG bins stay under BUDGET), leaf against Rust.
fn multi(
    leaves: bool,
    seed: u32,
    nheaps: usize,
    ops: usize,
) -> (Vec<(usize, BlockLoc)>, Vec<usize>) {
    let hs: Vec<_> = (0..nheaps).map(|_| new_heap()).collect();
    let mut tracker = LocTracker::new(&hs);
    let mut live: Vec<(usize, *mut u8, Option<SlabKey>)> =
        vec![(0usize, std::ptr::null_mut(), None); 2048];
    let mut s = seed;
    let mut rnd = || {
        s = s.wrapping_mul(1_103_515_245).wrapping_add(12345);
        (s >> 8) as usize
    };
    let mut trace = Vec::with_capacity(ops);
    let mut bigs = Vec::new();
    for i in 0..ops {
        let k = rnd() % live.len();
        let (hi, q, key) = live[k];
        if !q.is_null() {
            tracker.release(key);
            if leaves {
                free(hs[hi], q);
            } else {
                assert_eq!(heap::free(hs[hi], 0, q), 0);
            }
            live[k] = (0, std::ptr::null_mut(), None);
            continue;
        }
        let r = rnd();
        let hi = r % nheaps;
        let n = if r % 3 == 0 { r % 128 } else { 256 + r % 16000 };
        let p = if leaves {
            alloc(hs[hi], 0, n)
        } else {
            heap::alloc(hs[hi], 0, n).unwrap()
        };
        assert_eq!(heap::size(hs[hi], 0, p), Ok(n));
        let (loc, key) = tracker.record(hi, hs[hi], n, p);
        trace.push((hi, loc));
        live[k] = (hi, p, key);
        if i % 997 == 0 {
            bigs.push(tcache::probe().1);
        }
    }
    for (hi, p, _) in live.into_iter().filter(|e| !e.1.is_null()) {
        assert_eq!(heap::free(hs[hi], 0, p), 0);
    }
    for h in hs {
        assert!(vmmate_heap::walk::validate_heap(heap::heap_ref(h).unwrap()));
        heap::destroy(h);
    }
    (trace, bigs)
}

#[test]
fn several_heaps_match_rust() {
    let _g = serial();
    let mut near_full = false;
    for (seed, n) in [(3u32, 2usize), (11, 3), (29, 5)] {
        let (rust, leaf) = std::thread::spawn(move || {
            let rust = multi(false, seed, n, 60_000);
            (rust, multi(true, seed, n, 60_000))
        })
        .join()
        .unwrap();
        near_full |= rust.1.iter().any(|&b| b > 900_000);
        assert_eq!(rust.1, leaf.1, "seed {seed} heaps {n}: cached BIG bytes");
        let first = rust.0.iter().zip(&leaf.0).position(|(a, b)| a != b);
        assert_eq!(first, None, "seed {seed} heaps {n}: first differing block");
    }
    assert!(near_full, "the BIG budget was never near full");
}

/// Step C proof: unmodified `vmh_x64_alloc` and `vmh_x64_free` miss cleanly on cold Subheap
/// blocks (distinct `SUBHEAP_MAGIC != SEG_MAGIC`), fixed heaps, `HEAP_NO_SERIALIZE` heaps,
/// debug heaps, and medium blocks, and start hitting as soon as a small class crosses the
/// 18th-allocation LFH threshold.
#[test]
fn subheap_blocks_and_cold_classes_miss_cleanly() {
    let _g = serial();
    let h = new_heap();
    // Warm an unrelated class (128) so this thread's TCache way IS bound to `h`!
    // That ensures `vmh_x64_free` actually executes the radix lookup + magic check on the cold
    // Subheap blocks of class 64 (instead of missing early on way lookup).
    warm_class(h, 128);

    // First 17 allocations of size 64 go to Subheap: leaf_alloc misses, and leaf_free misses
    // cleanly on every Subheap pointer without corrupting it.
    let mut cold = Vec::new();
    for _ in 0..17 {
        assert!(
            leaf_alloc(h, 0, 64).is_none(),
            "cold class must miss vmh_x64_alloc"
        );
        let p = heap::alloc(h, 0, 64).unwrap();
        assert!(
            !leaf_free(h, p),
            "Subheap block must miss vmh_x64_free (SUBHEAP_MAGIC != SEG_MAGIC)"
        );
        assert!(heap::validate(h, 0, p));
        cold.push(p);
    }
    // 18th allocation activates LFH for class 64 -> subsequent leaf_alloc / leaf_free hit!
    let p18 = heap::alloc(h, 0, 64).unwrap();
    assert!(
        leaf_free(h, p18),
        "18th alloc is on LFH slab and must hit vmh_x64_free"
    );
    assert_eq!(
        leaf_alloc(h, 0, 64),
        Some(p18),
        "warm class must hit vmh_x64_alloc"
    );
    assert!(leaf_free(h, p18));

    // Cold Subheap pointers from allocs 1..=17 STILL miss vmh_x64_free even after class 64 is warm,
    // and free cleanly through Rust heap::free.
    for p in cold {
        assert!(!leaf_free(h, p));
        assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
    }

    // Medium block on the same warm heap also lives in Subheap and misses vmh_x64_free.
    let med = heap::alloc(h, 0, 32_768).unwrap();
    assert!(!leaf_free(h, med));
    assert_eq!(heap::free(h, 0, med), STATUS_SUCCESS);
    assert!(vmmate_heap::walk::validate_heap(heap::heap_ref(h).unwrap()));
    heap::destroy(h);

    // Fixed, HEAP_NO_SERIALIZE, and debug heaps stay on Subheap forever: leaves always miss.
    for (flags, max, gflags) in [
        (0u32, 0x40000usize, 0u32),
        (HEAP_NO_SERIALIZE, 0, 0),
        (
            0,
            0,
            FLG_HEAP_ENABLE_TAIL_CHECK | FLG_HEAP_ENABLE_FREE_CHECK,
        ),
    ] {
        let fh = heap::create(flags, std::ptr::null_mut(), max, max, gflags);
        assert!(!fh.is_null());
        for _ in 0..24 {
            assert!(leaf_alloc(fh, 0, 64).is_none());
            let p = heap::alloc(fh, 0, 64).unwrap();
            assert!(!leaf_free(fh, p));
            assert_eq!(heap::free(fh, 0, p), STATUS_SUCCESS);
        }
        assert!(vmmate_heap::walk::validate_heap(
            heap::heap_ref(fh).unwrap()
        ));
        heap::destroy(fh);
    }
}
