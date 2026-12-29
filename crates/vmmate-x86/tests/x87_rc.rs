//! FRNDINT and FIST/FISTP m32/m64 under every rounding control against Rosetta (in the
//! interpreter and in the JIT, whose native paths now honour RC: truncating conversions switch RC
//! around FISTP): the results, PE/C1/IE in the status word.

use vmmate_x86::Mode;
use vmmate_x86::jit::Config;
use vmmate_x86::testkit::{self, Case, GoldenOracle, Rng};

const SRC: &str = "
    .globl _f
    _f:
    fninit
    fldcw 0x40(%rsi)
    fldl (%rsi)
    frndint
    fstpl (%rdi)
    fnstsw 8(%rdi)
    fldl (%rsi)
    fistpl 16(%rdi)
    fnstsw 20(%rdi)
    fldl (%rsi)
    fistpll 24(%rdi)
    fnstsw 32(%rdi)
    fldl 8(%rsi)
    fistl 40(%rdi)
    fistpll 48(%rdi)
    fnstsw 56(%rdi)
    .globl _end
    _end:
";

fn value(rng: &mut Rng) -> f64 {
    let sign = if rng.below(2) == 0 { 1.0 } else { -1.0 };
    sign * match rng.below(8) {
        0 => (rng.below(2000) as f64) / 2.0,             // ties
        1 => rng.below(1 << 20) as f64,                  // integers
        2 => (rng.u64() >> 11) as f64 / 1024.0,          // large, fractional
        3 => 2147483647.0 + (rng.below(8) as f64) / 4.0, // the int32 edge
        4 => 9.223372036854775e18 * (rng.below(3) as f64 / 2.0 + 0.5), // the int64 edge
        5 => f64::from_bits(rng.u64() & 0x000f_ffff_ffff_ffff), // denormal
        6 => 0.0,
        _ => f64::from_bits((rng.u64() & 0x000f_ffff_ffff_ffff) | ((1000 + rng.below(70)) << 52)),
    }
}

#[test]
fn rounding_control_matches_rosetta() {
    let _g = testkit::lock();
    let Some(mut oracle) = GoldenOracle::start("x87_rc") else {
        return;
    };
    let obj = testkit::assemble(SRC).expect("assemble");
    let code = obj.func("f");
    let mut failures = Vec::new();
    for seed in 1..=1500u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x4c);
        let mut data = vec![0u8; 4096];
        let snap = testkit::random_snap(&mut rng, data.len() as u64);
        let (x, y) = (value(&mut rng), value(&mut rng));
        // RC in every mode, PC 53 or 64 bits (an unmasked PE is the interpreter's: its pending
        // exception model is not compared here)
        let cw: u16 = 0x027f | ((seed % 4) as u16) << 10 | ((seed % 3 == 0) as u16) << 8;
        // RSI = data + 0x100, RDI = data + 0x400 (testkit::random_snap)
        data[0x100..0x108].copy_from_slice(&x.to_le_bytes());
        data[0x108..0x110].copy_from_slice(&y.to_le_bytes());
        data[0x140..0x142].copy_from_slice(&cw.to_le_bytes());
        let want = oracle.run(code, &data, &snap);
        for (mname, mode) in [("interp", Mode::Interp), ("jit", Mode::Jit)] {
            let case = Case {
                name: "rc",
                code,
                data: &data,
                snap,
                flag_mask: 0,
            };
            let got = testkit::run_emulated(&case, mode, Config::default());
            let ok = match (&want, &got) {
                (Ok(w), Ok(g)) => w.1[0x400..0x43a] == g.1[0x400..0x43a],
                (Err(_), Err(_)) => true,
                _ => false,
            };
            if !ok {
                failures.push(format!(
                    "seed {seed} [{mname}] cw {cw:#06x} x {x:e} y {y:e}: rosetta {:02x?} | emu {:02x?}",
                    want.as_ref().map(|w| w.1[0x400..0x43a].to_vec()),
                    got.as_ref().map(|g| g.1[0x400..0x43a].to_vec()),
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} differences:\n{}",
        failures.len(),
        failures[..failures.len().min(8)].join("\n")
    );
}
