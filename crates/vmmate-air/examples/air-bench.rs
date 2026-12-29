//! Quick bench: time to build the golden module (three kernels) and write it as a metallib, and
//! the same for the bitcode alone. Release build: cargo run --release -p vmmate-air --example
//! air-bench -- [iterations]

use std::time::Instant;

use vmmate_air::air::AirTarget;
use vmmate_air::bitcode::{self, BitcodeOptions};
use vmmate_air::golden;

fn main() {
    let iters: u32 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(20_000);
    let target = AirTarget::metal31();
    let opts = BitcodeOptions::default();
    let mut bytes = 0usize;
    let t = Instant::now();
    for _ in 0..iters {
        bytes = golden::library(&target, None, &opts)
            .map(|v| v.len())
            .unwrap_or(0);
    }
    let full = t.elapsed().as_secs_f64() / f64::from(iters);
    let m = golden::module(&target, None);
    let mut bc = 0usize;
    let t = Instant::now();
    for _ in 0..iters {
        bc = bitcode::write(&m, &opts).map(|v| v.len()).unwrap_or(0);
    }
    let write = t.elapsed().as_secs_f64() / f64::from(iters);
    println!(
        "air-bench: {iters} iterations; build+metallib {:.1} us ({bytes} B); bitcode write {:.1} us ({bc} B)",
        full * 1e6,
        write * 1e6
    );
}
