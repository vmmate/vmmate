//! How long four x87 calculations take, instruction by instruction and as runs.
#![cfg(target_arch = "aarch64")]

use std::time::Instant;
use vmmate_x86::Mode;
use vmmate_x86::jit::{Config, fault};
use vmmate_x86::testkit::{self, Case, Snap};

/// (name, one pass). RBX: 16 floats at 0, 16 doubles at 0x40, 3.0 at 0xe0, outputs from 0x200.
/// Each leaves the stack as it found it.
const LOOPS: &[(&str, &str)] = &[
    (
        "a cubic polynomial",
        "flds 4(%rbx); fmuls 0(%rbx); fadds 8(%rbx); fmuls 0(%rbx); fadds 12(%rbx); \
         fmuls 0(%rbx); fadds 16(%rbx); fstps 0x200(%rbx)",
    ),
    (
        "a running total and its mean",
        "flds 0(%rbx); fstps 0x200(%rbx); flds 0x200(%rbx); fadds 4(%rbx); fstps 0x200(%rbx); \
         flds 0x200(%rbx); fadds 8(%rbx); fstps 0x200(%rbx); flds 0x200(%rbx); fdivl 0xe0(%rbx); \
         fstps 0x204(%rbx)",
    ),
    (
        "a value held at a limit",
        "flds 0(%rbx); fcoms 4(%rbx); fnstsw %ax; test $0x41, %ah; jne 1f; fstp %st(0); \
         flds 4(%rbx); fmuls 8(%rbx); jmp 2f; 1: fmuls 12(%rbx); 2: fadds 16(%rbx); \
         fstps 0x200(%rbx)",
    ),
    (
        "a checksum beside a product",
        "mov 0xc0(%rbx), %eax; flds 0(%rbx); add 0xc4(%rbx), %eax; fmuls 4(%rbx); \
         xor 0xc8(%rbx), %eax; fadds 8(%rbx); shl $2, %eax; fstps 0x200(%rbx); \
         mov %eax, 0x204(%rbx)",
    ),
];

/// X87_PEROP_PASSES passes (default 5000000): the best of five runs twice as long less the best of
/// five runs, so that translation is not in the time.
#[test]
#[ignore = "a speed test: it prints times and asserts none"]
fn x87_calculations_per_pass() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let passes: u64 = std::env::var("X87_PEROP_PASSES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5_000_000);
    let mut data = vec![0u8; 0x400];
    for k in 0..16 {
        let v = 1.0 + k as f64 / 8.0;
        data[4 * k..4 * k + 4].copy_from_slice(&(v as f32).to_le_bytes());
        data[0x40 + 8 * k..0x48 + 8 * k].copy_from_slice(&v.to_le_bytes());
    }
    data[0xc0..0xd0].copy_from_slice(&[7; 16]);
    data[0xe0..0xe8].copy_from_slice(&3f64.to_le_bytes());
    data[0x3f0..0x3f2].copy_from_slice(&0x27fu16.to_le_bytes());
    let single = Config::default().with_levers("x87_t1").unwrap();
    let runs = Config {
        x87_f64: true,
        ..single.with_levers("x87_neon,x87_range").unwrap()
    };
    for (name, body) in LOOPS {
        let src = format!(
            "_p:\nfldcw 0x3f0(%rbx)\n9:\n{}\ndec %rcx\njne 9b\n_e:\n",
            body.replace("; ", "\n")
        );
        let obj = testkit::assemble(&src).expect("assemble");
        let time = |cfg: Config, n: u64| {
            let w = testkit::window();
            let mut snap = Snap {
                rflags: 0x202,
                mxcsr: 0x1f80,
                ..Snap::default()
            };
            snap.gpr[1] = n;
            snap.gpr[3] = w.data;
            snap.gpr[4] = w.data + 0x8000;
            let case = Case {
                name,
                code: obj.func("p"),
                data: &data,
                snap,
                flag_mask: 0,
            };
            let t = Instant::now();
            let r = testkit::run_emulated(&case, Mode::Jit, cfg).expect("runs");
            (t.elapsed().as_secs_f64(), r.1)
        };
        let mut line = format!("x87_perop {name}:");
        for (arm, cfg) in [("single", single), ("runs", runs)] {
            let best = |n| (0..5).map(|_| time(cfg, n).0).fold(f64::MAX, f64::min);
            let took = best(2 * passes) - best(passes);
            line += &format!(" {arm} {:.2} ns", took / passes as f64 * 1e9);
        }
        eprintln!("{line}");
    }
}
