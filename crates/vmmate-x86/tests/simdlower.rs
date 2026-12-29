//! SIMDLOWER (`Config::simd_lower`, docs/designs/xlat-2x-plan.md 9): RCPPS/RCPSS and
//! RSQRTPS/RSQRTSS as FRECPE / FRSQRTE plus one exact Newton step in double. x86 defines the
//! bound, not the bits: |relative error| <= 1.5 * 2^-12, no flag raised, denormal operands
//! as zeros, tiny reciprocals flushed. Checked here: the bound over every mantissa of a binade
//! (RSQRT: two, its estimate depends on the exponent's parity) and RCP's flush band; the JIT
//! (the host's FRECPE / FRSQRTE) and the interpreter (crate::simdl's tables) bit for bit with
//! the switch on, MXCSR unchanged, under FTZ/DAZ too.

use vmmate_x86::jit::Config;
use vmmate_x86::{CpuState, Emulator, Exit, Mode, simdl, testkit};

const BOUND: f64 = 1.5 / 4096.0;

fn forced() -> bool {
    std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|n| n.trim() == "simdlower"))
}

fn rel(got: u32, want: f64) -> f64 {
    ((f32::from_bits(got) as f64 - want) / want).abs()
}

#[test]
fn rcp_is_within_the_bound_over_a_binade() {
    let mut worst = 0f64;
    for m in 0..1u32 << 23 {
        for e in [1u32, 127, 252] {
            let b = e << 23 | m;
            // (simdl::rcp's operands are below RCP_LIMIT)
            if b >= simdl::RCP_LIMIT {
                continue;
            }
            let r = simdl::rcp(b);
            let d = rel(r, 1.0 / f32::from_bits(b) as f64);
            worst = worst.max(d);
            assert!(d <= BOUND, "rcp {b:#x}: {r:#x} rel {d:e}");
            assert_eq!(simdl::rcp(b | 0x8000_0000), r | 0x8000_0000, "rcp -{b:#x}");
        }
    }
    assert!(worst < 2f64.powi(-15), "worst {worst:e}");
}

#[test]
fn rsqrt_is_within_the_bound_over_two_binades() {
    let mut worst = 0f64;
    for m in 0..1u32 << 23 {
        for e in [1u32, 2, 126, 127, 253, 254] {
            let b = e << 23 | m;
            let r = simdl::rsqrt(b);
            let d = rel(r, 1.0 / (f32::from_bits(b) as f64).sqrt());
            worst = worst.max(d);
            assert!(d <= BOUND, "rsqrt {b:#x}: {r:#x} rel {d:e}");
        }
    }
    assert!(worst < 2f64.powi(-14), "worst {worst:e}");
}

/// Below RCP_LIMIT every reciprocal is a normal single; from it on, x86's flush band.
#[test]
fn rcp_never_gives_a_denormal() {
    for b in 0x7e7f_0000..simdl::RCP_LIMIT {
        let r = simdl::rcp(b);
        assert!(r >= 0x0080_0000, "rcp {b:#x}: {r:#x} is a denormal");
        assert!(
            rel(r, 1.0 / f32::from_bits(b) as f64) <= BOUND,
            "rcp {b:#x}"
        );
    }
    const { assert!(simdl::RCP_LIMIT >= 0x7e7f_d000 && simdl::RCP_LIMIT <= 0x7e80_0c01) };
}

/// The operands of the JIT/interpreter comparison: the specials, RCP's band, every estimate
/// class at both exponent parities, and random bits.
fn inputs() -> Vec<u32> {
    let mut v = vec![
        0,
        0x8000_0000,
        1,
        0x8000_0001,
        0x007f_ffff,
        0x807f_ffff,
        0x0080_0000,
        0x8080_0000,
        0x3f80_0000,
        0xbf80_0000,
        0x7f7f_ffff,
        0xff7f_ffff,
        0x7f80_0000,
        0xff80_0000,
        0x7fc0_0000,
        0xffc0_0000,
        0x7f80_0001,
        0xff80_0001,
        0x7fbf_ffff,
        0x7e80_0000,
        0x7e80_0001,
        0xfe80_0000,
    ];
    v.extend((0x7e7f_d000..=0x7e80_0c01).step_by(7));
    for f in 0..512u32 {
        for e in [1u32, 2, 100, 101, 127, 128, 200, 201, 253, 254] {
            v.push(e << 23 | f << 14 | 0x1fff);
        }
    }
    let mut rng = testkit::Rng(0x5eed_0958);
    while v.len() % 4 != 0 || v.len() < 24_000 {
        v.push(rng.u64() as u32);
    }
    v
}

/// RCPPS, RSQRTPS, RCPSS and RSQRTSS over `input` (four lanes a step) in `mode`: the
/// outputs, four vectors a step, and MXCSR after.
fn run(mode: Mode, cfg: Config, input: &[u32], mxcsr: u32) -> (Vec<u32>, u32) {
    let obj = testkit::assemble(
        "_p:\n1: movups (%rbx),%xmm0\nrcpps %xmm0,%xmm1\nrsqrtps %xmm0,%xmm2\nmovaps %xmm0,%xmm3\n\
         rcpss %xmm0,%xmm3\nmovaps %xmm0,%xmm4\nrsqrtss %xmm0,%xmm4\nmovups %xmm1,(%rdi)\n\
         movups %xmm2,16(%rdi)\nmovups %xmm3,32(%rdi)\nmovups %xmm4,48(%rdi)\nadd $16,%rbx\n\
         add $64,%rdi\ndec %ecx\njnz 1b\n_e:\n",
    )
    .expect("assemble");
    let code = obj.func("p");
    let mut out = vec![0u32; input.len() * 4];
    let mut stack = vec![0u64; 64];
    let w = testkit::window();
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let mut emu = Emulator::with_config(mode, cfg);
    let end = w.code + code.len() as u64;
    emu.add_exit(end);
    let mut cpu = CpuState::new();
    cpu.rip = w.code;
    cpu.mxcsr = mxcsr;
    cpu.gpr[3] = input.as_ptr() as u64;
    cpu.gpr[7] = out.as_mut_ptr() as u64;
    cpu.gpr[1] = input.len() as u64 / 4;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 32 * 8;
    // SAFETY: code in the window, data in the vectors above.
    let e = unsafe { emu.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(end));
    (out, cpu.mxcsr)
}

#[test]
fn jit_and_interpreter_agree_with_the_switch_on() {
    let _g = testkit::lock();
    let input = inputs();
    let on = Config {
        simd_lower: true,
        ..Config::default()
    };
    for mxcsr in [0x1f80, 0x9fc0, 0x5f80, 0x3f80] {
        let (want, mi) = run(Mode::Interp, on, &input, mxcsr);
        let (got, mj) = run(Mode::Jit, on, &input, mxcsr);
        assert_eq!(mi, mxcsr, "interpreter raised a flag: {mi:#x}");
        assert_eq!(mj, mxcsr, "JIT raised a flag: {mj:#x}");
        for (k, (g, w)) in got.iter().zip(&want).enumerate() {
            let b = input[k / 16 * 4 + k % 4];
            assert_eq!(
                g,
                w,
                "mxcsr {mxcsr:#x} op {} of {b:#x}: JIT {g:#x}, interpreter {w:#x}",
                k / 4 % 4
            );
        }
        // the lowered values are other bits than the correctly rounded ones, and within the bound
        // (VMMATE_X86_LEVERS_FORCE=simdlower turns the switch on in every run: no off run)
        let (off, _) = run(Mode::Interp, Config::default(), &input, mxcsr);
        if !forced() {
            assert_ne!(off, want, "mxcsr {mxcsr:#x}: the switch changed nothing");
        }
        for (k, (&g, &o)) in got.iter().zip(&off).enumerate() {
            let (fg, fo) = (f32::from_bits(g), f32::from_bits(o));
            if fo.is_normal() && fg.is_normal() {
                assert!(
                    rel(g, fo as f64) <= 2.0 * BOUND,
                    "op {} lane {k}: {g:#x} vs {o:#x}",
                    k / 4 % 4
                );
            } else if !(fo == 0.0 && fg == 0.0) {
                assert_eq!(fg.is_nan(), fo.is_nan(), "lane {k}: {g:#x} vs {o:#x}");
            }
        }
    }
}

#[test]
fn the_switch_off_keeps_todays_bits() {
    let _g = testkit::lock();
    let input = inputs();
    let (want, _) = run(Mode::Interp, Config::default(), &input, 0x1f80);
    let (got, _) = run(Mode::Jit, Config::default(), &input, 0x1f80);
    assert_eq!(got, want);
}

/// ns per RCPPS + RSQRTPS pair in generated code, switch off and on
/// (`cargo test --test simdlower -- --ignored --nocapture bench`): a dependent chain (latency)
/// and four independent ones (throughput), from MXCSR with PE clear and set (today's code skips
/// its FPSR write when IXC is already set).
#[test]
#[ignore = "microbenchmark"]
fn bench_rcp_rsqrt_pair() {
    let _g = testkit::lock();
    const N: u64 = 20_000_000;
    let chain = "_p:\nmov $20000000,%ecx\n1: rcpps %xmm0,%xmm1\nrsqrtps %xmm1,%xmm0\ndec %ecx\njnz 1b\n_e:\n";
    let wide = "_p:\nmov $5000000,%ecx\n1: rcpps %xmm0,%xmm1\nrsqrtps %xmm0,%xmm2\nrcpps %xmm0,%xmm3\n\
                rsqrtps %xmm0,%xmm4\nrcpps %xmm0,%xmm5\nrsqrtps %xmm0,%xmm6\nrcpps %xmm0,%xmm7\n\
                rsqrtps %xmm0,%xmm8\ndec %ecx\njnz 1b\n_e:\n";
    for (name, src) in [("chain", chain), ("4 wide", wide)] {
        let code = testkit::assemble(src).expect("assemble").func("p").to_vec();
        let w = testkit::window();
        // SAFETY: the window is ours while the testkit lock is held.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        for mxcsr in [0x1f80u32, 0x1fa0] {
            for simd_lower in [false, true] {
                let cfg = Config {
                    simd_lower,
                    ..Config::default()
                };
                let mut best = f64::MAX;
                for _ in 0..3 {
                    let mut emu = Emulator::with_config(Mode::Jit, cfg);
                    let end = w.code + code.len() as u64;
                    emu.add_exit(end);
                    let mut cpu = CpuState::new();
                    cpu.rip = w.code;
                    cpu.mxcsr = mxcsr;
                    cpu.xmm[0] = [0x4000_0000_4000_0000, 0x4000_0000_4000_0000];
                    let t = std::time::Instant::now();
                    // SAFETY: code in the window; it touches no memory.
                    let e = unsafe { emu.run(&mut cpu) };
                    let ns = t.elapsed().as_nanos() as f64 / N as f64;
                    assert_eq!(e, Exit::Boundary(end));
                    best = best.min(ns);
                }
                println!("{name} mxcsr {mxcsr:#x} simd_lower {simd_lower}: {best:.2} ns per pair");
            }
        }
    }
}

/// The interpreter's and the JIT's outcomes of `case` under `cfg`, empty when equal: the state
/// diff, or with an unmasked MXCSR exception (#XM) the fault and the state at it.
fn compare(case: &testkit::Case, cfg: Config) -> String {
    let run = |mode| {
        testkit::run_emulated(case, mode, cfg).map_err(|f| {
            let c = testkit::last_state();
            format!(
                "{f:?} at rip {:#x} mxcsr {:#x} xmm {:x?} gpr {:x?}",
                c.rip, c.mxcsr, c.xmm, c.gpr
            )
        })
    };
    match (run(Mode::Interp), run(Mode::Jit)) {
        (Ok(want), Ok(got)) => testkit::diff(&want, &got, 0),
        (Err(w), Err(g)) if w == g => String::new(),
        (w, g) => format!("interpreter {:?}\nJIT {:?}\n", w.err(), g.err()),
    }
}

/// Step 2's integer forms (plan 9: PSHUFD, SHUFPS, SHUFPD, MOVMSKPS, CVTDQ2PD), every immediate:
/// the JIT with the switch on gives the interpreter's state, from random states and with the
/// operand in memory too, and the permute classes take fewer words than today's INS form.
#[test]
fn shuffles_movmsk_and_cvtdq2pd_match_the_interpreter() {
    use vmmate_x86::jit::{self, Jit};
    use vmmate_x86::testkit::{Case, Rng};
    let _g = testkit::lock();
    let on = Config {
        simd_lower: true,
        ..Config::default()
    };
    let classes = [
        0xe4u32, 0x4e, 0xb1, 0x1b, 0x44, 0xee, 0x50, 0xfa, 0xa0, 0xf5, 0x88, 0xdd,
    ];
    let mut failures = Vec::new();
    for imm in 0..256u32 {
        let src = format!(
            "_p:\npshufd ${imm},%xmm1,%xmm0\npshufd ${imm},(%rsi),%xmm10\nshufps ${imm},%xmm2,%xmm3\n\
             shufps ${imm},%xmm4,%xmm4\nshufps ${imm},(%rsi),%xmm11\nshufpd ${},%xmm5,%xmm6\n\
             shufpd ${},(%rsi),%xmm12\nmovmskps %xmm7,%eax\nmovmskps %xmm1,%r9d\nmovmskpd %xmm2,%ecx\n\
             cvtdq2pd %xmm8,%xmm9\ncvtdq2pd 16(%rsi),%xmm13\n_e:\n",
            imm & 3,
            imm >> 2 & 3
        );
        let obj = testkit::assemble(&src).expect("assemble");
        let code = obj.func("p");
        for seed in 0..4u64 {
            let mut rng = Rng(0x5eed_0958 ^ (imm as u64) << 8 ^ seed);
            let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
            let snap = testkit::random_snap(&mut rng, data.len() as u64);
            let case = Case {
                name: "simdlower2",
                code,
                data: &data,
                snap,
                flag_mask: 0,
            };
            let want = testkit::run_emulated(&case, Mode::Interp, on).expect("interp");
            let got = testkit::run_emulated(&case, Mode::Jit, on).expect("jit");
            let d = testkit::diff(&want, &got, 0);
            if !d.is_empty() {
                failures.push(format!("imm {imm:#x} seed {seed}:\n{d}"));
            }
        }
        if classes.contains(&imm) && !forced() {
            let one = testkit::assemble(&format!("_p:\npshufd ${imm},%xmm1,%xmm0\n_e:\n"))
                .expect("assemble");
            let (mut off, mut lo) = (Jit::new(Config::default()), Jit::new(on));
            let w = jit::codegen_words(&mut [&mut off, &mut lo], one.func("p"));
            let n = |x: &Option<Vec<u32>>| x.as_ref().expect("translated").len();
            assert!(
                n(&w[1]) < n(&w[0]),
                "pshufd {imm:#x}: {} words, today {}",
                n(&w[1]),
                n(&w[0])
            );
        }
    }
    assert!(
        failures.is_empty(),
        "{} differences:\n{}",
        failures.len(),
        failures[..failures.len().min(5)].join("")
    );
}

/// Step 2's conversions to integers (plan 9 (d), (h), (k)): CVT(T)SS2SI and CVT(T)SD2SI to 32
/// and 64 bits, CVT(T)PS2DQ and CVT(T)PD2DQ through FRINT32*/FRINT64* with the switch on give
/// the interpreter's results and MXCSR flags on every special and boundary operand, under each
/// rounding mode, FTZ/DAZ and from flags clear and set.
#[test]
fn conversions_to_integers_match_the_interpreter() {
    use vmmate_x86::testkit::{Case, Rng};
    let _g = testkit::lock();
    let on = Config {
        simd_lower: true,
        ..Config::default()
    };
    let obj = testkit::assemble(
        "_p:\ncvttss2si %xmm1,%eax\ncvtss2si %xmm1,%ecx\ncvttss2si %xmm1,%rdx\ncvtss2si %xmm1,%r8\n\
         cvttsd2si %xmm2,%r9d\ncvtsd2si %xmm2,%r10d\ncvttsd2si %xmm2,%r11\ncvtsd2si %xmm2,%rbx\n\
         cvttps2dq %xmm3,%xmm4\ncvtps2dq %xmm3,%xmm5\ncvttpd2dq %xmm6,%xmm7\ncvtpd2dq %xmm6,%xmm8\n\
         cvtsd2si (%rsi),%r12d\ncvttpd2dq 16(%rsi),%xmm9\n_e:\n",
    )
    .expect("assemble");
    let code = obj.func("p");
    let f32s: Vec<u32> = [
        0.0f32,
        -0.0,
        0.5,
        -0.5,
        1.5,
        -1.5,
        2.5,
        -2.5,
        2147483520.0,
        2147483648.0,
        -2147483648.0,
        -2147483904.0,
        9.2233715e18,
        9.223372e18,
        -9.223372e18,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::MAX,
        f32::MIN_POSITIVE,
    ]
    .iter()
    .map(|x| x.to_bits())
    .chain([
        0x7fc0_0000,
        0xff80_0001,
        0x0000_0001,
        0x8040_0000,
        0x7fa0_0000,
    ])
    .collect();
    let f64s: Vec<u64> = [
        0.0f64,
        -0.0,
        0.5,
        -0.5,
        1.5,
        2.5,
        -2.5,
        2147483647.0,
        2147483647.4,
        2147483647.5,
        2147483647.6,
        2147483648.0,
        -2147483648.0,
        -2147483648.4,
        -2147483648.5,
        -2147483649.0,
        9.223372036854775e18,
        9.223372036854776e18,
        -9.223372036854776e18,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::MAX,
        f64::MIN_POSITIVE,
    ]
    .iter()
    .map(|x| x.to_bits())
    .chain([
        0x7ff8_0000_0000_0000,
        0xfff0_0000_0000_0001,
        1,
        0x8000_0000_0000_0001,
    ])
    .collect();
    let mut failures = Vec::new();
    for seed in 0..1500u64 {
        let mut rng = Rng(0x5eed_2958 ^ seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut data = vec![0u8; 4096];
        let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
        let s = |rng: &mut Rng| *rng.pick(&f32s) as u64;
        let d = |rng: &mut Rng| *rng.pick(&f64s);
        snap.xmm[1][0] = s(&mut rng);
        snap.xmm[2][0] = d(&mut rng);
        snap.xmm[3] = [
            s(&mut rng) | s(&mut rng) << 32,
            s(&mut rng) | s(&mut rng) << 32,
        ];
        snap.xmm[6] = [d(&mut rng), d(&mut rng)];
        // (rsi is the data's 0x100: random_snap)
        data[0x100..0x108].copy_from_slice(&d(&mut rng).to_le_bytes());
        data[0x110..0x118].copy_from_slice(&d(&mut rng).to_le_bytes());
        data[0x118..0x120].copy_from_slice(&d(&mut rng).to_le_bytes());
        snap.mxcsr = [
            0x1f80, 0x3f80, 0x5f80, 0x7f80, 0x9fc0, 0x1fbf, 0x1fa0, 0xdfc0, 0x9f80, 0x1fc0, 0x1f00,
            0x0f80,
        ][(seed % 12) as usize];
        let case = Case {
            name: "simdlower-cvt",
            code,
            data: &data,
            snap,
            flag_mask: 0,
        };
        let df = compare(&case, on);
        if !df.is_empty() {
            failures.push(format!(
                "seed {seed} mxcsr {:#x} x1 {:#x} x2 {:#x}:\n{df}",
                snap.mxcsr, snap.xmm[1][0], snap.xmm[2][0]
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} differences:\n{}",
        failures.len(),
        failures[..failures.len().min(5)].join("")
    );
    // the lowered forms are the shorter ones (FEAT_FRINTTS is on every Apple M-series)
    // (VMMATE_X86_LEVERS_FORCE=simdlower turns the switch on in both: no word comparison)
    if vmmate_x86::jit::has_frintts() && !forced() {
        use vmmate_x86::jit::{self, Jit};
        for f in [
            "cvttsd2si %xmm2,%eax",
            "cvtsd2si %xmm2,%rax",
            "cvttss2si %xmm1,%eax",
            "cvtps2dq %xmm3,%xmm4",
            "cvttpd2dq %xmm6,%xmm7",
            "cvtpd2dq %xmm6,%xmm7",
        ] {
            let one = testkit::assemble(&format!("_p:\n{f}\n_e:\n")).expect("assemble");
            let (mut off, mut lo) = (Jit::new(Config::default()), Jit::new(on));
            let w = jit::codegen_words(&mut [&mut off, &mut lo], one.func("p"));
            let n = |x: &Option<Vec<u32>>| x.as_ref().expect("translated").len();
            assert!(
                n(&w[1]) < n(&w[0]),
                "{f}: {} words, today {}",
                n(&w[1]),
                n(&w[0])
            );
        }
    }
}

/// Step 2's packed compares (a game's main thread ran CMPPS UNORD/ORD through the
/// helper): CMPPS and CMPPD with every predicate, from a register and from memory, give the
/// interpreter's masks and MXCSR flags on NaN, SNaN, denormal, zero and infinite lanes, under
/// each rounding mode and FTZ/DAZ, from flags clear and set.
#[test]
fn packed_compares_match_the_interpreter() {
    use vmmate_x86::testkit::{Case, Rng};
    let _g = testkit::lock();
    let on = Config {
        simd_lower: true,
        ..Config::default()
    };
    let f32s = [
        0u32,
        0x8000_0000,
        1,
        0x8000_0001,
        0x007f_ffff,
        0x0080_0000,
        0x3f80_0000,
        0xbf80_0000,
        0x4000_0000,
        0x7f80_0000,
        0xff80_0000,
        0x7fc0_0000,
        0xffc0_0000,
        0x7fa0_0000,
        0xff80_0001,
    ];
    let f64s = [
        0u64,
        1 << 63,
        1,
        0x800f_ffff_ffff_ffff,
        0x0010_0000_0000_0000,
        0x3ff0_0000_0000_0000,
        0xbff0_0000_0000_0000,
        0x4000_0000_0000_0000,
        0x7ff0_0000_0000_0000,
        0xfff0_0000_0000_0000,
        0x7ff8_0000_0000_0000,
        0xfff8_0000_0000_0000,
        0x7ff4_0000_0000_0000,
        0xfff0_0000_0000_0001,
    ];
    // FTZ without DAZ runs with FPCR.FZ | IDE (jit::fpcr_stub): FZ flushes the inputs too, and
    // the input-denormal trap steps such an instruction exactly. A host without IDE (qemu has no
    // trap enables, fpx::host_enables) compares the flushed inputs, so those cases say nothing
    // about the lowering there (e.g. 102 EQ lanes under MXCSR 0x9f80)
    let ide = vmmate_x86::fpx::host_enables() & vmmate_x86::fpx::FPCR_IDE != 0;
    let mut skipped = 0;
    let mut failures = Vec::new();
    for pred in 0..8u32 {
        let src = format!(
            "_p:\ncmpps ${pred},%xmm1,%xmm0\ncmpps ${pred},(%rsi),%xmm2\ncmpps ${pred},%xmm3,%xmm3\n\
             cmppd ${pred},%xmm5,%xmm4\ncmppd ${pred},16(%rsi),%xmm6\n_e:\n"
        );
        let obj = testkit::assemble(&src).expect("assemble");
        let code = obj.func("p");
        for seed in 0..600u64 {
            let mut rng =
                Rng(0x5eed_3958 ^ (pred as u64) << 40 ^ seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let mut data = vec![0u8; 4096];
            let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
            let s = |rng: &mut Rng| {
                if rng.u64().is_multiple_of(5) {
                    rng.u64() as u32 as u64
                } else {
                    *rng.pick(&f32s) as u64
                }
            };
            let d = |rng: &mut Rng| {
                if rng.u64().is_multiple_of(5) {
                    rng.u64()
                } else {
                    *rng.pick(&f64s)
                }
            };
            for x in [0, 1, 2, 3] {
                snap.xmm[x] = [
                    s(&mut rng) | s(&mut rng) << 32,
                    s(&mut rng) | s(&mut rng) << 32,
                ];
            }
            for x in [4, 5, 6] {
                snap.xmm[x] = [d(&mut rng), d(&mut rng)];
            }
            // (rsi is the data's 0x100: random_snap)
            for k in 0..4 {
                let v = s(&mut rng) as u32;
                data[0x100 + 4 * k..0x104 + 4 * k].copy_from_slice(&v.to_le_bytes());
            }
            for k in 0..2 {
                data[0x110 + 8 * k..0x118 + 8 * k].copy_from_slice(&d(&mut rng).to_le_bytes());
            }
            // (IE unmasked, 0x1f00, is left out: with a NaN in one lane and a denormal in another
            // the interpreter's #XM state has IE and DE, the JIT run's IE only, for every
            // predicate, the ones lowered before SIMDLOWER too, not this switch)
            snap.mxcsr = [
                0x1f80, 0x3f80, 0x5f80, 0x7f80, 0x9fc0, 0x1fbf, 0x1f82, 0xdfc0, 0x9f80, 0x1fc0,
                0x0f80,
            ][(seed % 11) as usize];
            if !ide && snap.mxcsr & 0x8040 == 0x8000 {
                skipped += 1;
                continue;
            }
            let case = Case {
                name: "simdlower-cmp",
                code,
                data: &data,
                snap,
                flag_mask: 0,
            };
            let df = compare(&case, on);
            if !df.is_empty() {
                failures.push(format!(
                    "pred {pred} seed {seed} mxcsr {:#x}:\n{df}",
                    snap.mxcsr
                ));
            }
        }
    }
    if skipped != 0 {
        println!("packed compares: {skipped} FTZ-alone cases skipped, no FPCR.IDE on this host");
    }
    assert!(
        failures.is_empty(),
        "{} differences:\n{}",
        failures.len(),
        failures[..failures.len().min(5)].join("")
    );
}

/// ns per CMPPS/CMPPD UNORD or ORD in generated code, switch off (the helper) and on
/// (`cargo test --test simdlower -- --ignored --nocapture bench`): four independent compares a
/// loop step, the operands a NaN and a number.
#[test]
#[ignore = "microbenchmark"]
fn bench_cmpps_unord_ord() {
    let _g = testkit::lock();
    const N: u64 = 20_000_000;
    let src = "_p:\nmov $5000000,%ecx\n1: cmpunordps %xmm0,%xmm1\ncmpordps %xmm0,%xmm2\n\
               cmpunordpd %xmm0,%xmm3\ncmpordpd %xmm0,%xmm4\ndec %ecx\njnz 1b\n_e:\n";
    let code = testkit::assemble(src).expect("assemble").func("p").to_vec();
    let w = testkit::window();
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    for simd_lower in [false, true] {
        let cfg = Config {
            simd_lower,
            ..Config::default()
        };
        let mut best = f64::MAX;
        for _ in 0..3 {
            let mut emu = Emulator::with_config(Mode::Jit, cfg);
            let end = w.code + code.len() as u64;
            emu.add_exit(end);
            let mut cpu = CpuState::new();
            cpu.rip = w.code;
            cpu.mxcsr = 0x1f80;
            cpu.xmm[0] = [0x7fc0_0000_3f80_0000, 0x7ff8_0000_0000_0000];
            let t = std::time::Instant::now();
            // SAFETY: code in the window; it touches no memory.
            let e = unsafe { emu.run(&mut cpu) };
            let ns = t.elapsed().as_nanos() as f64 / N as f64;
            assert_eq!(e, Exit::Boundary(end));
            best = best.min(ns);
        }
        println!("cmp(un)ord ps/pd simd_lower {simd_lower}: {best:.2} ns per compare");
    }
}
