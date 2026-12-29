//! Cost of interp::exec for single decoded instructions (the JIT's helper path minus the
//! register spill/reload): `cargo run --release -p vmmate-x86 --example execbench`
use std::time::Instant;

use vmmate_x86::CpuState;
use vmmate_x86::decode::decode;

fn main() {
    let cases: &[(&str, &[u8])] = &[
        ("phaddw xmm0,xmm1", &[0x66, 0x0f, 0x38, 0x01, 0xc1]),
        ("fld st0", &[0xd9, 0xc0]),
        ("fstp st0", &[0xdd, 0xd8]),
        ("fadd st0,st1", &[0xd8, 0xc1]),
        ("fxch st1", &[0xd9, 0xc9]),
        ("nop", &[0x90]),
    ];
    let mut c = CpuState::new();
    vmmate_x86::x87::finit(&mut c);
    for (name, b) in cases {
        let i = decode(b, 0x1000).expect("decode");
        let n = 5_000_000u32;
        let t = Instant::now();
        for _ in 0..n {
            // SAFETY: register-only instructions.
            unsafe { vmmate_x86::interp::exec(&mut c, std::hint::black_box(&i)).unwrap() };
        }
        println!(
            "{name:<20} {:6.2} ns",
            t.elapsed().as_nanos() as f64 / n as f64
        );
    }
}
