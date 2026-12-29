//! x87 compares (FCOM/FCOMP/FCOMPP/FUCOM/FUCOMP/FUCOMPP, register and m32/m64 forms) and FSQRT
//! of random operand pairs against Rosetta: the status word after each (C3/C2/C0, C1, IE, PE,
//! TOP) through FNSTSW and the square root's bits, in the interpreter and in the JIT, whose
//! native x87 path now handles them (one game's i386 code ran ~1 M x87 compares per second
//! through the helper). Operands cover equal pairs, signed zeros, infinities, NaNs, tiny and
//! huge values and floats. FSQRT's C1 is not compared (see below).

use vmmate_x86::Mode;
use vmmate_x86::jit::Config;
use vmmate_x86::testkit::{self, Case, GoldenOracle, Rng};

const SRC: &str = "
    .globl _f
    _f:
    fninit
    fldl 8(%rsi)
    fldl (%rsi)
    fcom %st(1)
    fnstsw (%rdi)
    fucom %st(1)
    fnstsw 2(%rdi)
    fcoml 8(%rsi)
    fnstsw 4(%rdi)
    fcoms 0x10(%rsi)
    fnstsw 6(%rdi)
    fld %st(0)
    fcomp %st(2)
    fnstsw 8(%rdi)
    fld %st(0)
    fucomp %st(2)
    fnstsw 10(%rdi)
    fld %st(0)
    fcompl 8(%rsi)
    fnstsw 12(%rdi)
    fld %st(0)
    fabs
    fsqrt
    fstpl 16(%rdi)
    fnstsw 24(%rdi)
    fnclex
    fld %st(0)
    fsqrt
    fstpl 32(%rdi)
    fnstsw 40(%rdi)
    fnclex
    fcompp
    fnstsw 26(%rdi)
    fldl 8(%rsi)
    fldl (%rsi)
    fucompp
    fnstsw %ax
";

fn value(rng: &mut Rng) -> f64 {
    let sign = if rng.below(2) == 0 { 1.0 } else { -1.0 };
    match rng.below(10) {
        0 => sign * 0.0,
        1 => sign * f64::INFINITY,
        2 => f64::from_bits(0x7ff8_0000_0000_0000 | rng.below(1 << 20)), // QNaN
        3 => f64::from_bits(0x7ff0_0000_0000_0001 | rng.below(1 << 20)), // SNaN
        4 => sign * f64::from_bits((rng.u64() & 0x000f_ffff_ffff_ffff) | (rng.below(80) << 52)),
        5 => sign * (rng.below(64) as f64),
        6 => sign * f32::from_bits(rng.u64() as u32 & 0x7f7f_ffff) as f64,
        _ => {
            sign * f64::from_bits(
                (rng.u64() & 0x000f_ffff_ffff_ffff) | ((900 + rng.below(250)) << 52),
            )
        }
    }
}

#[test]
fn x87_compares_and_fsqrt_match_rosetta() {
    let _g = testkit::lock();
    let Some(mut oracle) = GoldenOracle::start("x87_cmp") else {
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
        let x = value(&mut rng);
        // half the pairs equal, or the same number as a float
        let y = match rng.below(4) {
            0 => x,
            _ => value(&mut rng),
        };
        let z = match rng.below(3) {
            0 => x as f32,
            _ => value(&mut rng) as f32,
        };
        // RSI = data + 0x100, RDI = data + 0x400 (testkit::random_snap)
        data[0x100..0x108].copy_from_slice(&x.to_le_bytes());
        data[0x108..0x110].copy_from_slice(&y.to_le_bytes());
        data[0x110..0x114].copy_from_slice(&z.to_le_bytes());
        snap.gpr[0] = 0;
        let want = oracle.run(code, &data, &snap).expect("oracle");
        for (mname, mode) in [("interp", Mode::Interp), ("jit", Mode::Jit)] {
            let case = Case {
                name: "x87cmp",
                code,
                data: &data,
                snap,
                flag_mask: 0,
            };
            let got = testkit::run_emulated(&case, mode, Config::default()).expect("emulated");
            let (mut w, mut g) = (want.1[0x400..0x42a].to_vec(), got.1[0x400..0x42a].to_vec());
            // FSQRT's C1 (rounded up) is that of the 64-bit-significand result on x86 (PC =
            // extended); the emulator keeps doubles and reports the double rounding's C1
            // (interpreter and JIT alike; a known model limit, not compared)
            for k in [25, 41] {
                w[k] &= !2;
                g[k] &= !2;
            }
            if w != g || want.0.gpr[0] & 0xffff != got.0.gpr[0] & 0xffff {
                failures.push(format!(
                    "seed {seed} [{mname}] x {x:e} y {y:e} z {z:e}: rosetta {w:02x?} ax {:#x} | emu {g:02x?} ax {:#x}",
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
