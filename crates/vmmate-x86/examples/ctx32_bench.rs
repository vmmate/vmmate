//! Time the i386 CONTEXT conversions a WoW64 system call does (store before, load after).
use std::hint::black_box;
use std::time::Instant;
use vmmate_x86::CpuState;
use vmmate_x86::btcpu::{I386_CONTEXT_SIZE, context_from_i386, context_to_i386, ctx32};

fn main() {
    let mut c = CpuState::new();
    c.bits32 = 1;
    let mut buf = [0u8; I386_CONTEXT_SIZE];
    let n = 2_000_000;
    let t = Instant::now();
    for _ in 0..n {
        context_to_i386(black_box(&c), black_box(&mut buf));
    }
    let to = t.elapsed().as_nanos() as f64 / n as f64;
    buf[..4].copy_from_slice(&ctx32::ALL.to_le_bytes());
    let t = Instant::now();
    for _ in 0..n {
        context_from_i386(black_box(&mut c), black_box(&buf));
    }
    let from = t.elapsed().as_nanos() as f64 / n as f64;
    let int = ctx32::CONTROL | ctx32::INTEGER;
    buf[..4].copy_from_slice(&int.to_le_bytes());
    let t = Instant::now();
    for _ in 0..n {
        context_from_i386(black_box(&mut c), black_box(&buf));
    }
    let from_int = t.elapsed().as_nanos() as f64 / n as f64;
    let key = vmmate_x86::btcpu::fp32_key(&c);
    let t = Instant::now();
    for _ in 0..n {
        vmmate_x86::btcpu::context_to_i386_regs(black_box(&c), black_box(&mut buf));
        if !black_box(&key).matches(black_box(&c)) {
            panic!();
        }
    }
    let regs_key = t.elapsed().as_nanos() as f64 / n as f64;
    println!(
        "to_i386 {to:.1} ns, from_i386 (ALL) {from:.1} ns, from_i386 (CONTROL|INTEGER) {from_int:.1} ns, regs + key {regs_key:.1} ns"
    );
}
