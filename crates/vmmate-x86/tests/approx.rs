//! RCPPS/RCPSS and RSQRTPS/RSQRTSS against Rosetta with a tolerance: x86 defines them only to
//! |relative error| <= 1.5 * 2^-12 (the exact bits differ between Intel and AMD); the emulator
//! returns the correctly rounded value. Special values (zero, infinity, NaN, negative inputs of
//! RSQRT) must agree exactly.

use vmmate_x86::Mode;
use vmmate_x86::jit::Config;
use vmmate_x86::testkit::{self, Case, GoldenOracle, Rng};

const SRC: &str = "
    .globl _approx
    _approx:
    rcpps %xmm1,%xmm0
    rsqrtps %xmm3,%xmm2
    rcpss %xmm5,%xmm4
    rsqrtss %xmm7,%xmm6
    rcpps 1f(%rip),%xmm8
    rsqrtps 1f(%rip),%xmm9
    rcpss 1f(%rip),%xmm10
    jmp 2f
    .p2align 4
    1: .long 0x00000000, 0x80000000, 0x7f800000, 0xff800000
    2:
";

fn close(want: u32, got: u32) -> bool {
    let (w, g) = (f32::from_bits(want), f32::from_bits(got));
    if w.is_nan() || g.is_nan() {
        return w.is_nan() && g.is_nan();
    }
    if w.is_infinite() || g.is_infinite() || w == 0.0 || g == 0.0 {
        return want == got || (w == 0.0 && g == 0.0 && (want ^ got) & 0x8000_0000 == 0);
    }
    ((g as f64 - w as f64) / w as f64).abs() <= 3.0 * f64::powi(2.0, -12)
}

#[test]
fn rcp_rsqrt_within_x86_accuracy() {
    let _g = testkit::lock();
    let Some(mut oracle) = GoldenOracle::start("approx") else {
        eprintln!("SKIP: x86 oracle not available");
        return;
    };
    let obj = testkit::assemble(SRC).expect("assemble");
    let code = obj.func("approx");
    let mut failures = Vec::new();
    for seed in 1..=40u64 {
        let mut rng = Rng(seed * 0x9e37_79b9);
        let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
        let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
        // positive and negative finite floats of every magnitude, some exact powers of two
        for x in snap.xmm.iter_mut() {
            for h in x.iter_mut() {
                let lo = (rng.u64() as u32 & 0x7fff_ffff) | ((rng.below(4) == 0) as u32) << 31;
                let hi = (rng.u64() as u32 & 0x7fff_ffff) | ((rng.below(4) == 0) as u32) << 31;
                *h = lo as u64 | (hi as u64) << 32;
            }
        }
        let case = Case {
            name: "approx",
            code,
            data: &data,
            snap,
            flag_mask: 0,
        };
        let want = oracle.run(code, &data, &snap).expect("oracle");
        let lower = Config {
            simd_lower: true,
            ..Config::default()
        };
        for (mname, mode, cfg) in [
            ("interp", Mode::Interp, Config::default()),
            ("jit", Mode::Jit, Config::default()),
            ("interp-simdlower", Mode::Interp, lower),
            ("jit-simdlower", Mode::Jit, lower),
        ] {
            let got = testkit::run_emulated(&case, mode, cfg).expect("emulated");
            for r in 0..16 {
                for half in 0..2 {
                    for lane in 0..2 {
                        let w = (want.0.xmm[r][half] >> (32 * lane)) as u32;
                        let g = (got.0.xmm[r][half] >> (32 * lane)) as u32;
                        if !close(w, g) {
                            failures.push(format!(
                                "seed {seed} [{mname}] xmm{r} lane {}: rosetta {w:#010x} ({}) emu {g:#010x} ({})",
                                2 * half + lane,
                                f32::from_bits(w),
                                f32::from_bits(g)
                            ));
                        }
                    }
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} lanes off:\n{}",
        failures.len(),
        failures[..failures.len().min(20)].join("\n")
    );
}

/// RCPSS / RSQRTSS / RCPPS / RSQRTPS (and, since emu-7's four-lane path, VRCPPS/VRSQRTPS xmm
/// and ymm, x86-emulator.md 10.37) in the JIT give
/// exactly the interpreter's value and leave MXCSR alone, on special and boundary operands: zeros,
/// denormals (taken as zero: infinities), infinities, QNaN/SNaN, negative operands, values
/// whose reciprocal is denormal (zero), normals; from clear, set and partly set flags (PE alone,
/// all but PE) and under FTZ+DAZ. No oracle.
#[test]
fn rcp_rsqrt_ss_jit_matches_interpreter() {
    let _g = testkit::lock();
    let obj = testkit::assemble(
        ".globl _f\n_f:\nrcpss %xmm1,%xmm0\nrsqrtss %xmm1,%xmm2\nrcpss (%rsi),%xmm3\nrsqrtss (%rsi),%xmm4\n\
         rcpps %xmm1,%xmm9\nrsqrtps %xmm1,%xmm10\nrcpps (%rsi),%xmm11\nrsqrtps %xmm12,%xmm12\n\
         vmovups (%rsi),%ymm13\nvrcpps %ymm13,%ymm14\nvrsqrtps (%rsi),%ymm15\nvrsqrtps %xmm1,%xmm5\n\
         vrcpps 0x20(%rsi),%xmm6\nvrsqrtps %ymm13,%ymm13\nvmovups %ymm14,0x300(%rdi)\n\
         vmovups %ymm15,0x320(%rdi)\nvmovups %ymm13,0x340(%rdi)\n.globl _end\n_end:\n",
    )
    .expect("assemble");
    let code = obj.func("f");
    let special = |rng: &mut Rng| -> u32 {
        let sign = (rng.below(3) == 0) as u32 * 0x8000_0000;
        let frac = rng.u64() as u32 & 0x7f_ffff;
        sign | match rng.below(10) {
            0 => 0,
            1 => frac | 1,                                 // denormal
            2 => 0x7f80_0000,                              // inf
            3 => 0x7fc0_0000 | frac,                       // QNaN
            4 => 0x7f80_0000 | (frac >> 1) | 1,            // SNaN
            5 => (253 + rng.below(2) as u32) << 23 | frac, // ~2^126..2^127: denormal reciprocal
            6 => 0x0080_0000 | frac,                       // smallest normals
            7 => 0x7f7f_ffff,
            _ => (rng.below(254) as u32 + 1) << 23 | frac,
        }
    };
    let mut failures = Vec::new();
    for seed in 1..=3000u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut data = vec![0u8; 4096];
        let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
        for r in [1, 12] {
            for h in 0..2 {
                snap.xmm[r][h] = special(&mut rng) as u64 | (special(&mut rng) as u64) << 32;
            }
        }
        let m = special(&mut rng);
        data[0x100..0x104].copy_from_slice(&m.to_le_bytes());
        for k in 1..12 {
            data[0x100 + 4 * k..0x104 + 4 * k].copy_from_slice(&special(&mut rng).to_le_bytes());
        }
        // flags clear, all set, only PE (the JIT then skips its FPSR restore),
        // all but PE, PE under FTZ+DAZ (the host's FZ), and each directed RC (the interpreter
        // rounds as the JIT's FPCR does)
        snap.mxcsr = [
            0x1f80, 0x1fbf, 0x1fa0, 0x1f9f, 0x9fe0, 0x3fa0, 0x5f80, 0x7fbf,
        ][(seed % 8) as usize];
        let case = Case {
            name: "rcp",
            code,
            data: &data,
            snap,
            flag_mask: 0,
        };
        // (Config::simd_lower, SIMDLOWER: other bits, the interpreter following the switch)
        for simd_lower in [false, true] {
            let base = Config {
                simd_lower,
                ..Config::default()
            };
            let want = testkit::run_emulated(&case, Mode::Interp, base).expect("interp");
            for cfg in [
                base,
                Config {
                    exact_de: true,
                    ..base
                },
            ] {
                let got = testkit::run_emulated(&case, Mode::Jit, cfg).expect("jit");
                let d = testkit::diff(&want, &got, 0);
                if !d.is_empty() {
                    failures.push(format!(
                        "seed {seed} simd_lower {simd_lower} x1 {:#010x} m {m:#010x} mxcsr {:#x}:\n{d}",
                        snap.xmm[1][0] as u32, snap.mxcsr
                    ));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} differences:\n{}",
        failures.len(),
        failures[..failures.len().min(10)].join("")
    );
}
