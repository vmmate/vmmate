//! SSE3 horizontal/alternating float ops (HADDPS/HSUBPS/ADDSUBPS and the PD forms) with NaN,
//! infinity and zero operands against Rosetta: which NaN propagates and the default NaN of
//! invalid operations. Rosetta flips the sign of a NaN a horizontal subtraction takes from its
//! second operand (x86 keeps it): with x86 rules the results match up to that sign
//! (`testkit::nan_sign_only`), and with `interp::ROSETTA_HOP_NAN_QUIRK` they match exactly.
//! SUBPS/SUBPD on the same inputs match exactly in both modes. MXCSR flags are not tracked.

use vmmate_x86::Mode;
use vmmate_x86::jit::Config;
use vmmate_x86::testkit::{self, Case, GoldenOracle, Rng};

const SRC: &str = "
    .globl _hops
    _hops:
    movaps %xmm0,%xmm8
    movaps %xmm0,%xmm9
    movaps %xmm0,%xmm10
    movaps %xmm2,%xmm11
    movaps %xmm2,%xmm12
    movaps %xmm2,%xmm13
    haddps %xmm1,%xmm8
    hsubps %xmm1,%xmm9
    addsubps %xmm1,%xmm10
    haddpd %xmm3,%xmm11
    hsubpd %xmm3,%xmm12
    addsubpd %xmm3,%xmm13
    hsubps %xmm8,%xmm8
    hsubpd %xmm11,%xmm11
    movaps %xmm0,%xmm14
    subps %xmm1,%xmm14
    movaps %xmm2,%xmm15
    subpd %xmm3,%xmm15
";

fn f32_special(rng: &mut Rng) -> u32 {
    let sign = (rng.below(2) as u32) << 31;
    let frac = rng.u64() as u32 & 0x3f_ffff;
    sign | match rng.below(7) {
        0 => 0x7fc0_0000 | frac,        // QNaN
        1 => 0x7f80_0000 | frac | 1,    // SNaN
        2 => 0x7f80_0000,               // inf
        3 => 0,                         // zero
        4 => 0x7fc0_0000,               // default-like QNaN
        _ => 0x3f80_0000 + (frac >> 4), // ~1.x
    }
}

fn f64_special(rng: &mut Rng) -> u64 {
    let sign = (rng.below(2)) << 63;
    let frac = rng.u64() & 0x7_ffff_ffff_ffff;
    sign | match rng.below(7) {
        0 => 0x7ff8_0000_0000_0000 | frac,
        1 => 0x7ff0_0000_0000_0000 | frac | 1,
        2 => 0x7ff0_0000_0000_0000,
        3 => 0,
        4 => 0x7ff8_0000_0000_0000,
        _ => 0x3ff0_0000_0000_0000 + (frac >> 4),
    }
}

#[test]
fn horizontal_ops_nan_rules_match_rosetta() {
    let _g = testkit::lock();
    let Some(mut oracle) = GoldenOracle::start("nan_hops") else {
        eprintln!("SKIP: x86 oracle not available");
        return;
    };
    let obj = testkit::assemble(SRC).expect("assemble");
    let code = obj.func("hops");
    let mut failures = Vec::new();
    for seed in 1..=300u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let data = vec![0u8; 256];
        let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
        for r in 0..2 {
            for h in 0..2 {
                let lo = f32_special(&mut rng) as u64;
                let hi = f32_special(&mut rng) as u64;
                snap.xmm[r][h] = lo | hi << 32;
            }
        }
        for r in 2..4 {
            for h in 0..2 {
                snap.xmm[r][h] = f64_special(&mut rng);
            }
        }
        let case = Case {
            name: "hops",
            code,
            data: &data,
            snap,
            flag_mask: 0,
        };
        let want = oracle.run(code, &data, &snap).expect("oracle");
        for (mname, mode, quirk) in [
            ("interp", Mode::Interp, false),
            ("jit", Mode::Jit, false),
            ("interp rosetta-quirk", Mode::Interp, true),
            ("jit rosetta-quirk", Mode::Jit, true),
        ] {
            vmmate_x86::interp::ROSETTA_HOP_NAN_QUIRK
                .store(quirk, std::sync::atomic::Ordering::Relaxed);
            let got = testkit::run_emulated(&case, mode, Config::default()).expect("emulated");
            for r in 8..16 {
                let lane = |v: [u64; 2], k: usize| (v[k / 2] >> (32 * (k % 2))) as u32;
                let ok = (0..4).all(|k| {
                    let (p, q) = (lane(want.0.xmm[r], k), lane(got.0.xmm[r], k));
                    p == q || (!quirk && r < 14 && testkit::nan_sign_only(p, q))
                });
                if !ok {
                    failures.push(format!(
                        "seed {seed} [{mname}] xmm{r}: in x0 {:016x?} x1 {:016x?} x2 {:016x?} x3 {:016x?} rosetta {:016x?} emu {:016x?}",
                        snap.xmm[0], snap.xmm[1], snap.xmm[2], snap.xmm[3], want.0.xmm[r], got.0.xmm[r]
                    ));
                }
            }
        }
    }
    vmmate_x86::interp::ROSETTA_HOP_NAN_QUIRK.store(false, std::sync::atomic::Ordering::Relaxed);
    assert!(
        failures.is_empty(),
        "{} differences:\n{}",
        failures.len(),
        failures[..failures.len().min(12)].join("\n")
    );
}
