// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-heap/LICENSE)
#![no_main]

#[path = "../../tests/common/mod.rs"]
mod common;

use std::sync::{Mutex, OnceLock};

use vmmate_heap::{HEAP_GROWABLE, HEAP_NO_SERIALIZE, HEAP_ZERO_MEMORY, STATUS_SUCCESS, heap, walk};

/// A live block: its heap, address, requested size and fill seed.
#[derive(Clone, Copy)]
struct Blk {
    h: usize,
    p: usize,
    n: usize,
    seed: u8,
}

/// The process heap and two more, shared by both threads (blocks freed by either thread).
fn shared() -> &'static [usize; 3] {
    static S: OnceLock<[usize; 3]> = OnceLock::new();
    S.get_or_init(|| {
        common::UNMAP_ON_RELEASE.store(true, std::sync::atomic::Ordering::Relaxed);
        let p = common::init() as usize;
        let mk = |f| heap::create(f, std::ptr::null_mut(), 0, 0, 0) as usize;
        [p, mk(0), mk(HEAP_GROWABLE)]
    })
}

static POOL: Mutex<Vec<Blk>> = Mutex::new(Vec::new());

fn fill(b: &Blk) {
    // SAFETY: the block has b.n bytes.
    let s = unsafe { std::slice::from_raw_parts_mut(b.p as *mut u8, b.n) };
    for (i, x) in s.iter_mut().enumerate() {
        *x = b.seed.wrapping_add(i as u8);
    }
}

/// Every byte of a block up to 4 KiB, and its first and last 2 KiB beyond that, below `upto`.
fn check(b: &Blk, upto: usize) {
    let n = b.n.min(upto);
    // SAFETY: the block has at least n bytes.
    let s = unsafe { std::slice::from_raw_parts(b.p as *const u8, n) };
    let ok = |i: usize| s[i] == b.seed.wrapping_add(i as u8);
    if n <= 4096 {
        assert!((0..n).all(ok), "block content");
    } else {
        assert!((0..2048).chain(n - 2048..n).all(ok), "block content");
    }
}

fn size_of(a: u16) -> usize {
    let v = (a >> 2) as usize;
    match a & 3 {
        0 => v & 255,
        1 => v & 4095,
        2 => (v * 5) & 0xffff,
        _ if v & 15 == 0 => 0x30000 + (v & 0xff) * 4096,
        _ => v & 1023,
    }
}

/// Free a block, checking its content and size first.
fn release(b: Blk) {
    check(&b, usize::MAX);
    assert_eq!(heap::size(b.h as *mut u8, 0, b.p as *const u8), Ok(b.n));
    assert_eq!(
        heap::free(b.h as *mut u8, 0, b.p as *mut u8),
        STATUS_SUCCESS
    );
}

/// One thread's op stream: 3 bytes per op.
fn run(t: usize, ops: &[u8]) {
    let sh = shared();
    let mut private: Vec<(usize, bool)> = Vec::new();
    let mut mine: Vec<Blk> = Vec::new();
    let mut seed = t as u8 * 101;
    for op in ops.chunks_exact(3) {
        let a = u16::from_le_bytes([op[1], op[2]]);
        seed = seed.wrapping_add(13);
        let use_private = op[0] & 0x80 != 0 && !private.is_empty();
        match op[0] & 7 {
            0 => {
                let (h, fixed) = if use_private {
                    private[a as usize % private.len()]
                } else {
                    (sh[op[1] as usize % 3], false)
                };
                let n = size_of(a);
                let zero = op[0] & 0x40 != 0;
                let r = heap::alloc(h as *mut u8, if zero { HEAP_ZERO_MEMORY } else { 0 }, n);
                let p = match r {
                    Ok(p) => p as usize,
                    Err(e) => {
                        assert!(fixed, "alloc {n} on a growable heap: {e:#x}");
                        continue;
                    }
                };
                if zero {
                    // SAFETY: the block has n bytes.
                    assert!(
                        unsafe { std::slice::from_raw_parts(p as *const u8, n) }
                            .iter()
                            .all(|&x| x == 0)
                    );
                }
                let b = Blk { h, p, n, seed };
                fill(&b);
                if use_private {
                    mine.push(b);
                } else {
                    POOL.lock().unwrap().push(b);
                }
            }
            1 | 2 | 3 => {
                let b = if use_private {
                    if mine.is_empty() {
                        continue;
                    }
                    mine.swap_remove(a as usize % mine.len())
                } else {
                    let mut pool = POOL.lock().unwrap();
                    if pool.is_empty() {
                        continue;
                    }
                    let i = a as usize % pool.len();
                    pool.swap_remove(i)
                };
                let keep = match op[0] & 7 {
                    1 => {
                        release(b);
                        None
                    }
                    2 => {
                        let n = size_of(a.rotate_left(5));
                        // SAFETY: b.p is a live block of b.h.
                        match unsafe { heap::realloc(b.h as *mut u8, 0, b.p as *mut u8, n) } {
                            Ok(p) => {
                                let moved = Blk {
                                    p: p as usize,
                                    n,
                                    ..b
                                };
                                check(&moved, b.n);
                                let nb = Blk { seed, ..moved };
                                fill(&nb);
                                Some(nb)
                            }
                            Err(_) => {
                                check(&b, usize::MAX);
                                Some(b)
                            }
                        }
                    }
                    _ => {
                        assert_eq!(heap::size(b.h as *mut u8, 0, b.p as *const u8), Ok(b.n));
                        Some(b)
                    }
                };
                if let Some(b) = keep {
                    if use_private {
                        mine.push(b);
                    } else {
                        POOL.lock().unwrap().push(b);
                    }
                }
            }
            4 => {
                let h = if use_private {
                    private[a as usize % private.len()].0
                } else {
                    sh[op[1] as usize % 3]
                };
                heap::compact(h as *mut u8, 0);
            }
            5 => {
                let h = sh[op[1] as usize % 3] as *mut u8;
                assert!(heap::lock(h));
                if let Ok(p) = heap::alloc(h, 0, size_of(a)) {
                    assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
                }
                assert!(heap::unlock(h));
            }
            6 if private.len() < 4 => {
                let fixed = op[1] & 1 != 0;
                let flags = if op[1] & 2 != 0 { HEAP_NO_SERIALIZE } else { 0 }
                    | if fixed { 0 } else { HEAP_GROWABLE };
                let max = if fixed {
                    0x10000 + (a as usize & 0xff) * 0x1000
                } else {
                    0
                };
                let h = heap::create(flags, std::ptr::null_mut(), max, 0, 0) as usize;
                assert_ne!(h, 0);
                private.push((h, fixed));
            }
            7 if !private.is_empty() => {
                let (h, _) = private.swap_remove(a as usize % private.len());
                if op[1] & 1 == 0 {
                    for b in mine.iter().filter(|b| b.h == h) {
                        check(b, usize::MAX);
                    }
                }
                mine.retain(|b| b.h != h);
                assert!(heap::destroy(h as *mut u8).is_null());
            }
            _ => {}
        }
    }
    for b in mine.drain(..) {
        release(b);
    }
    for (h, _) in private {
        assert_eq!(walk::check(h as *mut u8), Ok(()));
        assert!(heap::destroy(h as *mut u8).is_null());
    }
}

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let Some((&split, ops)) = data.split_first() else {
        return;
    };
    let sh = shared();
    let cut = (split as usize * ops.len() / 255) / 3 * 3;
    let (a, b) = ops.split_at(cut.min(ops.len()));
    std::thread::scope(|s| {
        s.spawn(|| run(0, a));
        s.spawn(|| run(1, b));
    });
    for b in POOL.lock().unwrap().drain(..) {
        release(b);
    }
    for &h in sh {
        assert_eq!(walk::check(h as *mut u8), Ok(()));
    }
});
