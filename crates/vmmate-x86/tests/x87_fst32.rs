//! FST/FSTP m32 of random doubles against Rosetta: the stored bits and the status word
//! (PE, C1 = rounded up, UE/OE, TOP) through FNSTSW, in the interpreter and in the JIT, whose
//! native path now handles inexact stores (one game's i386 code stored 0.3 M inexact
//! floats per second through the helper). Values cover halfway cases, the float range edges,
//! float denormals and both signs.

use vmmate_x86::Mode;
use vmmate_x86::jit::Config;
use vmmate_x86::testkit::{self, Case, GoldenOracle, Rng};

const SRC: &str = "
    .globl _f
    _f:
    fninit
    fldl (%rsi)
    fsts (%rdi)
    fnstsw 4(%rdi)
    fstps 8(%rdi)
    fnstsw 12(%rdi)
    fnclex
    fldl 8(%rsi)
    fstps 16(%rdi)
    fnstsw %ax
";

fn value(rng: &mut Rng) -> f64 {
    let sign = if rng.below(2) == 0 { 1.0 } else { -1.0 };
    let f = |x: f64| x * sign;
    match rng.below(9) {
        0 => f(f32::MAX as f64 * (1.0 + rng.below(1000) as f64 / 1e9)), // around overflow
        1 => f(f32::MIN_POSITIVE as f64 * (rng.below(2000) as f64 / 1000.0)), // tiny
        2 => {
            // a float plus exactly half an ulp (ties to even)
            let x = f32::from_bits(rng.u64() as u32 & 0x7f7f_ffff).abs() as f64;
            let ulp = (f32::from_bits((x as f32).to_bits() + 1) as f64 - x as f32 as f64).abs();
            f(x + ulp / 2.0)
        }
        3 => f(rng.below(1 << 30) as f64 + 0.5),
        4 => f(f64::from_bits(
            0x3ff0_0000_0000_0000 | (rng.u64() & 0xf_ffff_ffff_ffff),
        )),
        5 => f(f32::from_bits(rng.u64() as u32 & 0x7f7f_ffff) as f64), // exact
        _ => f(f64::from_bits(
            (rng.u64() & 0x000f_ffff_ffff_ffff) | ((900 + rng.below(250)) << 52),
        )),
    }
}

#[test]
fn fst_m32_matches_rosetta() {
    let _g = testkit::lock();
    let Some(mut oracle) = GoldenOracle::start("x87_fst32") else {
        eprintln!("SKIP: x86 oracle not available");
        return;
    };
    let obj = testkit::assemble(SRC).expect("assemble");
    let code = obj.func("f");
    let mut failures = Vec::new();
    for seed in 1..=3000u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut data = vec![0u8; 4096];
        let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
        let (x, y) = (value(&mut rng), value(&mut rng));
        // RSI = data + 0x100, RDI = data + 0x400 (testkit::random_snap)
        data[0x100..0x108].copy_from_slice(&x.to_le_bytes());
        data[0x108..0x110].copy_from_slice(&y.to_le_bytes());
        snap.gpr[0] = 0;
        let want = oracle.run(code, &data, &snap).expect("oracle");
        for (mname, mode) in [("interp", Mode::Interp), ("jit", Mode::Jit)] {
            let case = Case {
                name: "fst32",
                code,
                data: &data,
                snap,
                flag_mask: 0,
            };
            let got = testkit::run_emulated(&case, mode, Config::default()).expect("emulated");
            let (w, g) = (&want.1[0x400..0x414], &got.1[0x400..0x414]);
            if w != g || want.0.gpr[0] & 0xffff != got.0.gpr[0] & 0xffff {
                failures.push(format!(
                    "seed {seed} [{mname}] x {x:e} y {y:e}: rosetta {w:02x?} ax {:#x} | emu {g:02x?} ax {:#x}",
                    want.0.gpr[0] & 0xffff,
                    got.0.gpr[0] & 0xffff
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} differences:\n{}",
        failures.len(),
        failures[..failures.len().min(12)].join("\n")
    );
}
