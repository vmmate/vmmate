// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-heap/LICENSE)
//! Fast-path timing (ignored by default):
//! `cargo test --release -p vmmate-heap --test fastpath -- --ignored --nocapture`.
//! The oracle/bench.c "small 8-512" workload on the process heap: a 1024-block live window per
//! thread; VMMATE_HEAP_BENCH_OPS (per thread, default 20 M) and VMMATE_HEAP_BENCH_THREADS (1 and 4).
//! VMMATE_HEAP_BENCH_MODE=realloc runs the realloc 16-4K workload instead.

mod common;

use std::time::Instant;
use vmmate_heap::heap;

fn worker(h: usize, ops: u32, seed: u32, base: usize, span: u32) {
    let h = h as *mut u8;
    let mut live = vec![std::ptr::null_mut::<u8>(); 1024];
    let mut s = seed;
    let mut rnd = || {
        s = s.wrapping_mul(1_103_515_245).wrapping_add(12345);
        s >> 8
    };
    let realloc = std::env::var("VMMATE_HEAP_BENCH_MODE").is_ok_and(|m| m == "realloc");
    for _ in 0..ops {
        let k = (rnd() % 1024) as usize;
        if realloc {
            let n = 16 + (rnd() % 4096) as usize;
            live[k] = if live[k].is_null() {
                heap::alloc(h, 0, n).unwrap()
            } else {
                // SAFETY: a live block of this heap.
                unsafe { heap::realloc(h, 0, live[k], n) }.unwrap()
            };
            continue;
        }
        if !live[k].is_null() {
            heap::free(h, 0, live[k]);
        }
        let p = heap::alloc(h, 0, base + (rnd() % span) as usize).unwrap();
        // SAFETY: a live block of at least 8 bytes.
        unsafe { p.write_volatile(1) };
        live[k] = p;
    }
    for p in live.into_iter().filter(|p| !p.is_null()) {
        heap::free(h, 0, p);
    }
}

#[test]
#[ignore = "timing, run by hand"]
fn small_alloc_free_ns_per_op() {
    let h = common::init() as usize;
    let env = |k: &str, d: u32| {
        std::env::var(k)
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(d)
    };
    let ops = env("VMMATE_HEAP_BENCH_OPS", 20_000_000);
    for threads in [1, env("VMMATE_HEAP_BENCH_THREADS", 4)] {
        let t = Instant::now();
        // VMMATE_HEAP_BENCH_DISJOINT=1: thread i allocates only 8 + 128 i .. 135 + 128 i bytes
        // (its own size classes), to separate slab sharing from heap-lock contention
        let disjoint = env("VMMATE_HEAP_BENCH_DISJOINT", 0) != 0;
        let hs: Vec<_> = (0..threads)
            .map(|i| {
                let (base, span) = if disjoint {
                    (8 + 128 * i as usize, 128)
                } else {
                    (8, 505)
                };
                std::thread::spawn(move || worker(h, ops, 7 + i, base, span))
            })
            .collect();
        hs.into_iter().for_each(|j| j.join().unwrap());
        let mops = f64::from(ops * threads) / t.elapsed().as_secs_f64() / 1e6;
        println!("small 8-512 process heap, {threads} threads: {mops:.1} Mops/s");
    }
}

#[test]
#[ignore = "timing, run by hand"]
fn pair_alloc_free_ns() {
    let h = common::init();
    let iters: u32 = std::env::var("VMMATE_HEAP_BENCH_OPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(2_000_000);
    for n in [16usize, 64, 1024] {
        let mut best = f64::MAX;
        for _ in 0..5 {
            let t = Instant::now();
            for _ in 0..iters {
                let p = heap::alloc(h, 0, n).unwrap();
                // SAFETY: a live block of n bytes.
                unsafe { p.write_volatile(1) };
                heap::free(h, 0, p);
            }
            best = best.min(t.elapsed().as_secs_f64() * 1e9 / f64::from(iters));
        }
        println!("pair {n} B, process heap: {best:.2} ns");
    }
}

#[test]
fn window_churn_ns() {
    let h = common::init();
    let iters: usize = std::env::var("VMMATE_HEAP_BENCH_OPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(2_000_000);
    for spread in [0usize, 1, 7] {
        let mut best = f64::MAX;
        for _ in 0..5 {
            let mut w = [core::ptr::null_mut::<u8>(); 64];
            let t = Instant::now();
            for i in 0..iters {
                let k = (i * 37) & 63;
                if !w[k].is_null() {
                    heap::free(h, 0, w[k]);
                }
                w[k] = heap::alloc(h, 0, 48 + (i & spread) * 8).unwrap();
            }
            best = best.min(t.elapsed().as_secs_f64() * 1e9 / iters as f64);
            for p in w {
                heap::free(h, 0, p);
            }
        }
        println!(
            "window 64 x {} sizes from 48 B, process heap: {best:.2} ns",
            spread + 1
        );
    }
}
