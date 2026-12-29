// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-bstats/LICENSE)
//! The counters' cost per bump (BC1): `cargo test --release -p vmmate-bstats --test bench -- --nocapture`.
//! Prints ns per call for: a plain local add (the floor), `unix::add` with counting off (one
//! relaxed load and a branch), `unix::add` with counting on (pthread key lookup + relaxed load
//! and store into the thread's row), and a cached `Row::add` (callers that keep the row).
//! It asserts only generous ceilings (a shared cloud machine is noisy); the numbers are the result.
#![cfg(unix)]

use std::hint::black_box;
use std::time::Instant;
use vmmate_bstats::{col, module, unix};

const N: u64 = 20_000_000;

fn per_call(f: impl Fn(u64)) -> f64 {
    let mut best = f64::MAX;
    for _ in 0..5 {
        let t = Instant::now();
        for i in 0..N {
            f(black_box(i));
        }
        best = best.min(t.elapsed().as_nanos() as f64 / N as f64);
    }
    best
}

#[test]
fn bump_cost() {
    let local = std::cell::Cell::new(0u64);
    let floor = per_call(|i| local.set(local.get().wrapping_add(i & 1)));
    let off = per_call(|i| unix::add(col::SRV, i & 1));
    assert!(unix::open(module::NTDLL));
    let on = per_call(|i| unix::add(col::SRV, i & 1));
    let row = unix::row();
    let cached = per_call(|i| row.add(col::SRV, i & 1));
    // contention check: 4 threads bumping their own rows (no shared line: no slowdown expected)
    let t = Instant::now();
    let hs: Vec<_> = (0..4)
        .map(|_| {
            std::thread::spawn(|| {
                for i in 0..N {
                    unix::add(col::SRV, black_box(i) & 1);
                }
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    let par = t.elapsed().as_nanos() as f64 / N as f64;
    println!(
        "bstats bump ns/call: floor {floor:.2}, off {off:.2}, on {on:.2}, cached row {cached:.2}, 4 threads on (wall per call per thread) {par:.2}"
    );
    if cfg!(debug_assertions) {
        return; // the ceilings are for the release build the doc line names
    }
    assert!(off < 5.0 && on < 50.0 && cached < 20.0, "ceilings");
}
