//! MXCSR's controls (RC, FTZ, DAZ) for every SSE/AVX float operation class against Rosetta
//! (golden data `tests/golden/mxcsr_ctl.txt`; x86-emulator.md 10.15): single
//! instructions over values that make the controls matter (denormals of both signs, values just
//! below and above the smallest normal, products and quotients that land there, sums that need
//! rounding, overflow, the specials), under each rounding control and with FTZ and DAZ off, both
//! on, and one alone.
//!
//! - The interpreter is exact in every combination: the whole final state is compared.
//! - The JIT (generated code under FPCR: RMode from RC, FZ for FTZ or DAZ; FTZ alone adds
//!   FPCR.IDE, whose traps re-run an instruction with a denormal input in the interpreter; DAZ
//!   alone runs in the interpreter: jit::fpcr_stub) is compared in every combination, apart from
//!   its documented deviations: ARM detects tininess before rounding, so a result that rounds up
//!   to the smallest normal is flushed to a zero, with UE (`band`, counted); MIN/MAX under
//!   FTZ|DAZ return a selected denormal unflushed (`band_x`, counted).
//! - x87 arithmetic and loads after such an LDMXCSR are unaffected (the x87 runs switch to the
//!   default FPCR, translate.rs `x87_zone`).

use vmmate_x86::Mode;
use vmmate_x86::jit::Config;
use vmmate_x86::testkit::{self, Case, GoldenOracle, Rng, Snap};

/// (instruction, double operands, class)
const OPS: &[(&str, bool, &str)] = &[
    ("addss %xmm1,%xmm0", false, "arith"),
    ("subsd %xmm1,%xmm0", true, "arith"),
    ("mulss %xmm1,%xmm0", false, "arith"),
    ("mulpd %xmm1,%xmm0", true, "arith"),
    ("divps %xmm1,%xmm0", false, "arith"),
    ("divsd %xmm1,%xmm0", true, "arith"),
    ("addps %xmm1,%xmm0", false, "arith"),
    ("subpd %xmm1,%xmm0", true, "arith"),
    ("sqrtss %xmm1,%xmm0", false, "sqrt"),
    ("sqrtpd %xmm1,%xmm0", true, "sqrt"),
    ("minss %xmm1,%xmm0", false, "minmax"),
    ("maxps %xmm1,%xmm0", false, "minmax"),
    ("minpd %xmm1,%xmm0", true, "minmax"),
    ("maxsd %xmm1,%xmm0", true, "minmax"),
    ("cmpps $1,%xmm1,%xmm0", false, "cmp"),
    ("cmpsd $0,%xmm1,%xmm0", true, "cmp"),
    ("comiss %xmm1,%xmm0", false, "cmp"),
    ("ucomisd %xmm1,%xmm0", true, "cmp"),
    ("cvtsd2ss %xmm1,%xmm0", true, "cvt"),
    ("cvtpd2ps %xmm1,%xmm0", true, "cvt"),
    ("cvtss2sd %xmm1,%xmm0", false, "cvt"),
    ("cvtps2pd %xmm1,%xmm0", false, "cvt"),
    ("cvtsi2ss %rax,%xmm0", false, "cvt"),
    ("cvtsi2sdq %rax,%xmm0", false, "cvt"),
    ("cvtdq2ps %xmm1,%xmm0", false, "cvt"),
    ("cvtps2dq %xmm1,%xmm0", false, "cvt-int"),
    ("cvtpd2dq %xmm1,%xmm0", true, "cvt-int"),
    ("cvtss2si %xmm1,%eax", false, "cvt-int"),
    ("cvtsd2si %xmm1,%rax", true, "cvt-int"),
    ("cvttss2si %xmm1,%eax", false, "cvt-int"),
    ("cvttpd2dq %xmm1,%xmm0", true, "cvt-int"),
    ("roundss $4,%xmm1,%xmm0", false, "round"),
    ("roundpd $12,%xmm1,%xmm0", true, "round"),
    ("roundsd $1,%xmm1,%xmm0", true, "round"),
    ("haddps %xmm1,%xmm0", false, "sse3"),
    ("addsubpd %xmm1,%xmm0", true, "sse3"),
    ("dpps $0xff,%xmm1,%xmm0", false, "dp"),
    ("dppd $0x31,%xmm1,%xmm0", true, "dp"),
    ("vaddps %ymm1,%ymm0,%ymm2", false, "avx"),
    ("vmulpd %xmm1,%xmm0,%xmm2", true, "avx"),
    ("vdivss %xmm1,%xmm0,%xmm2", false, "avx"),
    ("vmaxps %xmm1,%xmm0,%xmm2", false, "avx"),
    ("vsqrtsd %xmm1,%xmm0,%xmm2", true, "avx"),
    ("vfmadd231ps %xmm1,%xmm0,%xmm2", false, "fma"),
    ("vfmadd213sd %xmm1,%xmm0,%xmm2", true, "fma"),
    ("vfnmsub132pd %xmm1,%xmm0,%xmm2", true, "fma"),
    ("vcvtps2ph $4,%xmm1,%xmm0", false, "f16c"),
    ("vcvtps2ph $0,%xmm1,%xmm0", false, "f16c"),
    ("vcvtph2ps %xmm1,%xmm0", false, "f16c"),
    // x87 under MXCSR's controls: unaffected (FLD m32 of a denormal float, an x87 sum)
    (
        "movss %xmm1,(%rdi); flds (%rdi); fstpl 8(%rdi); movsd 8(%rdi),%xmm0",
        false,
        "x87",
    ),
    (
        "movsd %xmm1,(%rdi); fldl (%rdi); fld1; faddp; fmul %st(0),%st(0); fstpl 8(%rdi); movsd 8(%rdi),%xmm0",
        true,
        "x87",
    ),
    // guest flags living in NZCV across an x87 zone's end and an LDMXCSR (both may call
    // jit::fpcr_stub, which must not touch NZCV: a DEC/JNZ loop around x87 code under FTZ|DAZ
    // looped for ever before)
    (
        "mov $5,%ecx; 2: fldl 8(%rdi); fmul %st(0),%st; fstpl 8(%rdi); dec %ecx; jnz 2b; movq 8(%rdi),%xmm0",
        true,
        "nzcv",
    ),
    (
        "stmxcsr 16(%rdi); orl $0x8040,16(%rdi); cmp %eax,%ecx; ldmxcsr 16(%rdi); setb %dl; movzbl %dl,%edx; movq %rdx,%xmm0",
        false,
        "nzcv",
    ),
    // STMXCSR after a flush (PE with UE), LDMXCSR mid-snippet
    ("mulps %xmm1,%xmm0; stmxcsr 16(%rdi)", false, "stmxcsr"),
    (
        "stmxcsr 16(%rdi); orl $0x8040,16(%rdi); ldmxcsr 16(%rdi); mulsd %xmm1,%xmm0; stmxcsr 20(%rdi)",
        true,
        "ldmxcsr",
    ),
];

fn f32v(rng: &mut Rng) -> u32 {
    let sign = (rng.below(2) as u32) << 31;
    let frac = rng.u64() as u32 & 0x7f_ffff;
    sign | match rng.below(13) {
        0 | 1 => frac | 1,                             // denormal
        2 => 0x80_0000 + (frac & 7),                   // just above the smallest normal
        3 => 0x7f_ffff - (frac & 7),                   // just below it
        4 => (64 + rng.below(3) as u32) << 23 | frac,  // ~2^-63: products near 2^-126
        5 => (190 + rng.below(3) as u32) << 23 | frac, // ~2^63: quotients near 2^-126
        6 => 0x3f80_0000 | (frac & 0xff),              // 1 + a few ulps (rounding)
        // 1 - a few ulps: times a value just above the smallest normal, a product that
        // rounds to the smallest normal from below (FTZ's tininess after rounding)
        10 => 0x3f7f_ffff - (frac & 3),
        7 => 0x3380_0000 | frac,          // ~2^-24 (sums with 1 round)
        8 => 0x7f7f_ff00 | (frac & 0xff), // near the largest (overflow)
        9 => [0, 0x7f80_0000, 0x7fc0_0000][rng.below(3) as usize],
        _ => 0x3f00_0000 + (frac >> 2),
    }
}

fn f64v(rng: &mut Rng) -> u64 {
    let sign = rng.below(2) << 63;
    let frac = rng.u64() & 0xf_ffff_ffff_ffff;
    sign | match rng.below(14) {
        0 | 1 => frac | 1,
        2 => (1 << 52) + (frac & 7),
        3 => (1 << 52) - 1 - (frac & 7),
        4 => (511 + rng.below(3)) << 52 | frac,  // ~2^-512
        5 => (1534 + rng.below(3)) << 52 | frac, // ~2^511
        6 => 0x3ff0_0000_0000_0000 | (frac & 0xff),
        12 => 0x3fef_ffff_ffff_ffff - (frac & 3),
        7 => 0x3ca0_0000_0000_0000 | frac,
        8 => 0x7fef_ffff_ffff_ff00 | (frac & 0xff),
        // a double that is a float denormal or near the float's smallest normal (CVTSD2SS)
        9 => (874 + rng.below(23)) << 52 | frac,
        10 => (896 + rng.below(2)) << 52 | frac,
        11 => [0, 0x7ff0_0000_0000_0000, 0x7ff8_0000_0000_0000][rng.below(3) as usize],
        _ => 0x3fe0_0000_0000_0000 + (frac >> 2),
    }
}

/// MXCSR's controls for seed `k`: RC = k % 4, then FTZ/DAZ none, both, FTZ, DAZ.
fn ctl(k: u64) -> u32 {
    let rc = (k % 4) as u32;
    let fd = [0, 0x8040, 0x8000, 0x40][(k / 4 % 4) as usize];
    rc << 13 | fd
}

/// The JIT's band deviation (module comment): lanes of `g` holding a zero where `w` has the
/// smallest normal of the same sign. `minmax`: the MIN/MAX deviation under FTZ|DAZ instead
/// (x86-emulator.md 10.15): lanes holding a denormal where `w` has the zero of its sign.
fn band_x(w: &Snap, g: &mut Snap, minmax: bool) -> bool {
    let mut hit = false;
    for r in 0..16 {
        for h in 0..2 {
            let (wv, gv) = (w.xmm[r][h], &mut g.xmm[r][h]);
            for (sign, min, mask) in [
                (1u64 << 63, 1u64 << 52, u64::MAX),
                (1 << 31, 1 << 23, 0xffff_ffff),
                (1 << 63, 1 << 55, 0xffff_ffff << 32),
            ] {
                let (wl, gl) = (wv & mask, *gv & mask);
                let exp = (sign - min) & mask & !sign;
                let dev = if minmax {
                    wl & !sign == 0 && gl & sign == wl & sign && gl & exp == 0 && gl != wl
                } else {
                    wl & !sign == min && gl == wl & sign
                };
                // (MIN/MAX: each lane on its own; the band: the rest of the word equal)
                if dev && (minmax || wv & !mask == *gv & !mask) {
                    *gv = (*gv & !mask) | wl;
                    hit = true;
                }
            }
        }
    }
    hit
}

fn band(w: &Snap, g: &mut Snap) -> bool {
    band_x(w, g, false)
}

#[test]
fn mxcsr_controls_match_rosetta() {
    let _g = testkit::lock();
    // (bit-exact against the interpreter: no throttled FTZ-alone traps)
    vmmate_x86::jit::fault::set_fp_throttle(false);
    let Some(mut oracle) = GoldenOracle::start("mxcsr_ctl") else {
        eprintln!("SKIP: x86 oracle not available");
        return;
    };
    let mut failures = Vec::new();
    let mut bands = 0;
    let mut minmax_devs = 0;
    let mut per_class: std::collections::BTreeMap<&str, (u32, u32)> = Default::default();
    for &(op, dbl, class) in OPS {
        let src = format!(".globl _op\n_op:\n{op}\n");
        let obj = testkit::assemble(&src).expect("assemble");
        let code = obj.func("op");
        for seed in 0..64u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ op.len() as u64 ^ 0x3c);
            let data = vec![0u8; 0x800];
            let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
            let c = ctl(seed);
            snap.mxcsr = (0x1f80 | c) as u64;
            for r in 0..3 {
                for h in 0..2 {
                    snap.xmm[r][h] = if dbl {
                        f64v(&mut rng)
                    } else {
                        f32v(&mut rng) as u64 | (f32v(&mut rng) as u64) << 32
                    };
                }
            }
            // CVTSI2SS/SD: integers that need rounding
            snap.gpr[0] = rng.u64() >> rng.below(40);
            let case = Case {
                name: "mxcsr_ctl",
                code,
                data: &data,
                snap,
                flag_mask: 0,
            };
            let want = oracle.run(code, &data, &snap).expect("oracle");
            for (mname, mode) in [("interp", Mode::Interp), ("jit", Mode::Jit)] {
                let cfg = Config {
                    exact_de: true,
                    ..Config::default()
                };
                let mut got = testkit::run_emulated(&case, mode, cfg).expect("emulated");
                let e = per_class.entry(class).or_default();
                e.0 += 1;
                if mode == Mode::Jit && c & 0x8040 != 0 && band(&want.0, &mut got.0) {
                    bands += 1;
                    // (FZ's flush raises UE where x86 has none)
                    got.0.mxcsr &= !(got.0.mxcsr & !want.0.mxcsr & 0x10);
                }
                if mode == Mode::Jit
                    && c & 0x8040 == 0x8040
                    && (op.contains("min") || op.contains("max"))
                    && band_x(&want.0, &mut got.0, true)
                {
                    minmax_devs += 1;
                }
                if mode == Mode::Jit && class == "x87" {
                    // documented: the JIT's x87 code adds its host flags to MXCSR (10.24)
                    got.0.mxcsr &= !(got.0.mxcsr & !want.0.mxcsr & 0x3d);
                }
                // HSUB/ADDSUB NaN sign: a Rosetta deviation (testkit::nan_sign_only)
                let d = testkit::diff_with(&want, &got, 0, class == "sse3");
                if !d.is_empty() {
                    e.1 += 1;
                    failures.push(format!(
                        "{op} [{mname}] mxcsr {:#x} x0 {:016x?} x1 {:016x?} x2 {:016x?} rax {:#x}:\n{d}",
                        snap.mxcsr, snap.xmm[0], snap.xmm[1], snap.xmm[2], snap.gpr[0]
                    ));
                }
            }
        }
    }
    eprintln!(
        "mxcsr_ctl: per class (runs, differences) {per_class:?}; JIT band cases {bands}, MIN/MAX under FTZ|DAZ {minmax_devs}"
    );
    assert!(
        failures.is_empty(),
        "{} differences:\n{}",
        failures.len(),
        failures[..failures.len().min(12)].join("\n")
    );
}

/// FTZ's tininess after rounding (SDM vol. 1 4.9.1.5): exact results just below the smallest
/// normal that round up to it are not flushed by x86 (nor by Rosetta); the interpreter matches,
/// the JIT flushes them (FPCR.FZ detects tininess before rounding: the documented deviation).
#[test]
fn ftz_tininess_after_rounding() {
    let _g = testkit::lock();
    // (bit-exact against the interpreter: no throttled FTZ-alone traps)
    vmmate_x86::jit::fault::set_fp_throttle(false);
    let Some(mut oracle) = GoldenOracle::start("mxcsr_band") else {
        eprintln!("SKIP: x86 oracle not available");
        return;
    };
    // (instruction, xmm0, xmm1, xmm2)
    let cases: &[(&str, u64, u64, u64)] = &[
        // (2^-126 + 2^-149) * (1 - 2^-24): just below 2^-126, rounds up to it
        ("mulss %xmm1,%xmm0", 0x0080_0001, 0x3f7f_ffff, 0),
        (
            "mulsd %xmm1,%xmm0",
            0x0010_0000_0000_0001,
            0x3fef_ffff_ffff_ffff,
            0,
        ),
        ("divss %xmm1,%xmm0", 0x0080_0001, 0x3f80_0001, 0),
        ("cvtsd2ss %xmm1,%xmm0", 0, 0x380f_ffff_f000_0000, 0),
        ("vfmadd213ss %xmm2,%xmm1,%xmm0", 0x0080_0001, 0x3f7f_ffff, 0),
        // and one that stays tiny after rounding: flushed by both
        ("mulss %xmm1,%xmm0", 0x0080_0001, 0x3f7f_fffc, 0),
    ];
    let mut failures = Vec::new();
    let mut flushed_by_jit = 0;
    for &(op, x0, x1, x2) in cases {
        let src = format!(".globl _op\n_op:\n{op}\n");
        let obj = testkit::assemble(&src).expect("assemble");
        let code = obj.func("op");
        for mx in [0x9f80u64, 0xdf80, 0xbf80, 0xff80] {
            let data = vec![0u8; 0x800];
            let mut rng = Rng(mx ^ x0);
            let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
            snap.mxcsr = mx | 0x40;
            snap.xmm[0] = [x0, 0];
            snap.xmm[1] = [x1, 0];
            snap.xmm[2] = [x2, 0];
            let case = Case {
                name: "mxcsr_band",
                code,
                data: &data,
                snap,
                flag_mask: 0,
            };
            let want = oracle.run(code, &data, &snap).expect("oracle");
            let got = testkit::run_emulated(&case, Mode::Interp, Config::default()).expect("emu");
            let d = testkit::diff(&want, &got, 0);
            if !d.is_empty() {
                failures.push(format!("{op} mxcsr {:#x} [interp]:\n{d}", snap.mxcsr));
            }
            let mut got = testkit::run_emulated(&case, Mode::Jit, Config::default()).expect("emu");
            if band(&want.0, &mut got.0) {
                flushed_by_jit += 1;
                got.0.mxcsr &= !(got.0.mxcsr & !want.0.mxcsr & 0x10);
            }
            let d = testkit::diff(&want, &got, 0);
            if !d.is_empty() {
                failures.push(format!("{op} mxcsr {:#x} [jit]:\n{d}", snap.mxcsr));
            }
        }
    }
    eprintln!("mxcsr_band: JIT flushed {flushed_by_jit} band results");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// FTZ alone and DAZ alone in generated code, against the interpreter (no oracle needed):
/// denormal inputs under FTZ alone trap (FPCR.IDE) and their instruction runs in the
/// interpreter; DAZ alone, set by a translated LDMXCSR mid-block, leaves generated code for the
/// interpreter (a denormal product is kept, not flushed as FPCR.FZ would). A loop makes the
/// trapping instruction run in a translated block more than once.
#[test]
fn split_controls_jit_matches_interpreter() {
    let _g = testkit::lock();
    // (bit-exact against the interpreter: no throttled FTZ-alone traps)
    vmmate_x86::jit::fault::set_fp_throttle(false);
    let traps0 = vmmate_x86::jit::fault::FP_TRAPS.load(std::sync::atomic::Ordering::Relaxed);
    let daz0 = vmmate_x86::jit::DAZ_STEPS.load(std::sync::atomic::Ordering::Relaxed);
    // (code, mxcsr, xmm0, xmm1)
    let cases: &[(&str, u64, u64, u64)] = &[
        // FTZ alone: a denormal input is kept (x86), FZ would flush it
        (
            "mov $3,%ecx; 2: addss %xmm1,%xmm0; dec %ecx; jnz 2b",
            0x9f80,
            0x0000_0001,
            0x0000_0003,
        ),
        (
            "mulsd %xmm1,%xmm0; addsd %xmm1,%xmm0",
            0x9f80,
            0x0000_0000_0000_0005,
            0x4000_0000_0000_0000,
        ),
        (
            "vaddps %ymm1,%ymm0,%ymm2; vmaxps %ymm2,%ymm1,%ymm3",
            0x9f80,
            0x0000_0001_3f80_0000,
            0x8000_0002_0000_0007,
        ),
        (
            "minps %xmm1,%xmm0; cvtss2sd %xmm0,%xmm2; ucomiss %xmm1,%xmm0; setb %al",
            0x9f80,
            0x0000_0001,
            0x8000_0001,
        ),
        // FTZ alone: a tiny result is flushed (no denormal input, no trap)
        ("mulss %xmm1,%xmm0", 0x9f80, 0x0080_0000, 0x3e00_0000),
        // DAZ alone from the start, and set mid-block by LDMXCSR
        (
            "mulss %xmm1,%xmm0; addss %xmm0,%xmm0",
            0x1fc0,
            0x0080_0000,
            0x3e00_0000,
        ),
        (
            "stmxcsr 16(%rdi); orl $0x40,16(%rdi); ldmxcsr 16(%rdi); mulss %xmm1,%xmm0; addss %xmm1,%xmm2; stmxcsr 20(%rdi)",
            0x1f80,
            0x0080_0000,
            0x3e00_0000,
        ),
        // and back to the default from DAZ alone
        (
            "stmxcsr 16(%rdi); andl $0xffbf,16(%rdi); ldmxcsr 16(%rdi); mulss %xmm1,%xmm0; stmxcsr 20(%rdi)",
            0x1fc0,
            0x0000_0001,
            0x4000_0000,
        ),
    ];
    let mut failures = Vec::new();
    for &(op, mx, x0, x1) in cases {
        let src = format!(".globl _op\n_op:\n{op}\n");
        let obj = testkit::assemble(&src).expect("assemble");
        let code = obj.func("op");
        let data = vec![0u8; 0x800];
        let mut rng = Rng(mx ^ x0 ^ 0x51);
        let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
        snap.mxcsr = mx;
        snap.xmm[0] = [x0, x0.rotate_left(32)];
        snap.xmm[1] = [x1, x1.rotate_left(32)];
        let case = Case {
            name: "mxcsr_split",
            code,
            data: &data,
            snap,
            flag_mask: 0,
        };
        let cfg = Config {
            exact_de: true,
            ..Config::default()
        };
        let want = testkit::run_emulated(&case, Mode::Interp, cfg).expect("interp");
        let got = testkit::run_emulated(&case, Mode::Jit, cfg).expect("jit");
        let d = testkit::diff(&want, &got, 0);
        if !d.is_empty() {
            failures.push(format!("{op} mxcsr {mx:#x}:\n{d}"));
        }
    }
    let traps =
        vmmate_x86::jit::fault::FP_TRAPS.load(std::sync::atomic::Ordering::Relaxed) - traps0;
    let daz = vmmate_x86::jit::DAZ_STEPS.load(std::sync::atomic::Ordering::Relaxed) - daz0;
    eprintln!(
        "mxcsr_split: {traps} FP traps, {daz} DAZ-alone interpreter steps, host traps {}",
        vmmate_x86::jit::fault::FP_TRAPS_HOST.load(std::sync::atomic::Ordering::Relaxed)
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(traps >= 4, "FTZ alone: denormal inputs trap ({traps})");
    assert!(daz >= 3, "DAZ alone: the interpreter runs ({daz})");
}

/// FTZ alone over random special values, generated code against the interpreter: sequences
/// whose float operations trap (FPCR.IDE) at any point must restart exactly (multi-operation
/// translations such as 256-bit FMA, NaN fixup tails, MIN/MAX, compares).
#[test]
fn ftz_alone_traps_restart_exactly() {
    let _g = testkit::lock();
    // (bit-exact against the interpreter: no throttled FTZ-alone traps)
    vmmate_x86::jit::fault::set_fp_throttle(false);
    const SNIPS: &[(&str, bool)] = &[
        (
            "vfnmsub231sd %xmm11,%xmm3,%xmm11; vfmadd213pd 64(%rdi),%ymm3,%ymm11",
            true,
        ),
        (
            "vfmadd231pd %ymm1,%ymm3,%ymm11; vfmsub132ps %ymm11,%ymm1,%ymm3",
            true,
        ),
        (
            "vaddpd %ymm1,%ymm3,%ymm11; vmulps 64(%rdi),%ymm11,%ymm1",
            true,
        ),
        ("vmaxpd %ymm1,%ymm3,%ymm11; vminps %ymm11,%ymm1,%ymm3", true),
        (
            "sqrtsd %xmm1,%xmm3; addsd %xmm3,%xmm11; cmpltpd %xmm1,%xmm11",
            true,
        ),
        (
            "divps %xmm1,%xmm3; haddps %xmm3,%xmm11; cvtps2pd %xmm11,%xmm1",
            false,
        ),
        (
            "vdpps $0xff,%ymm1,%ymm3,%ymm11; vroundpd $1,%ymm3,%ymm1",
            false,
        ),
        (
            "mulsd %xmm1,%xmm3; ucomisd %xmm3,%xmm11; seta %al; cvtsd2ss %xmm3,%xmm1",
            true,
        ),
    ];
    let mut failures = Vec::new();
    for &(op, dbl) in SNIPS {
        let src = format!(
            ".globl _op\n_op:\nvinsertf128 $1,(%rdi),%ymm1,%ymm1; vinsertf128 $1,16(%rdi),%ymm3,%ymm3; vinsertf128 $1,32(%rdi),%ymm11,%ymm11\n{op}\nvextractf128 $1,%ymm1,96(%rdi); vextractf128 $1,%ymm3,112(%rdi); vextractf128 $1,%ymm11,128(%rdi)\n"
        );
        let obj = testkit::assemble(&src).expect("assemble");
        let code = obj.func("op");
        for seed in 0..400u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ op.len() as u64);
            let mut data = vec![0u8; 0x800];
            let mut v = || {
                if dbl {
                    f64v(&mut rng)
                } else {
                    f32v(&mut rng) as u64 | (f32v(&mut rng) as u64) << 32
                }
            };
            let vals: Vec<u64> = (0..16).map(|_| v()).collect();
            for (k, x) in vals.iter().take(12).enumerate() {
                data[8 * k..8 * k + 8].copy_from_slice(&x.to_le_bytes());
            }
            let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
            snap.mxcsr = 0x1f80 | 0x8000 | (seed % 4) << 13;
            for (r, k) in [(1, 12), (3, 13), (11, 14)] {
                snap.xmm[r] = [vals[k], vals[(k + 3) % 16]];
            }
            let case = Case {
                name: "mxcsr_ftz_restart",
                code,
                data: &data,
                snap,
                flag_mask: 0,
            };
            let cfg = Config::default();
            let want = testkit::run_emulated(&case, Mode::Interp, cfg).expect("interp");
            let got = testkit::run_emulated(&case, Mode::Jit, cfg).expect("jit");
            let d = testkit::diff(&want, &got, 0);
            if !d.is_empty() {
                failures.push(format!("{op} mxcsr {:#x} seed {seed}:\n{d}", snap.mxcsr));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} differences:\n{}",
        failures.len(),
        failures[..failures.len().min(6)].join("\n")
    );
}

/// A trap storm under FTZ alone (every iteration has a denormal input): the thread is throttled
/// to plain FPCR.FZ after [`vmmate_x86::jit::fault::FP_TRAP_BURST`] traps in a millisecond,
/// so the loop costs a bounded multiple of the same loop under FTZ|DAZ (no traps) instead of
/// ~5 us per iteration. Prints the bench numbers.
#[test]
fn ftz_alone_trap_storm_is_throttled() {
    use std::sync::atomic::Ordering::Relaxed;
    use vmmate_x86::jit::fault;
    let _g = testkit::lock();
    const N: u64 = 1_000_000;
    let src = format!(
        ".globl _op\n_op:\nmov ${N},%ecx\n2: addss %xmm1,%xmm0; mulss %xmm1,%xmm2; dec %ecx; jnz 2b\n"
    );
    let obj = testkit::assemble(&src).expect("assemble");
    let code = obj.func("op");
    let data = vec![0u8; 0x100];
    let time = |mx: u64, throttle: bool| {
        fault::set_fp_throttle(throttle);
        let mut rng = Rng(7);
        let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
        snap.mxcsr = mx;
        snap.xmm[0] = [0, 0];
        // a denormal input in every iteration
        snap.xmm[1] = [0x0000_0003, 0];
        snap.xmm[2] = [0x3f80_0000, 0];
        let case = Case {
            name: "mxcsr_storm",
            code,
            data: &data,
            snap,
            flag_mask: 0,
        };
        let t0 = (
            fault::FP_TRAPS.load(Relaxed),
            fault::FP_THROTTLES.load(Relaxed),
        );
        let t = std::time::Instant::now();
        testkit::run_emulated(&case, Mode::Jit, Config::default()).expect("jit");
        let el = t.elapsed();
        (
            el,
            fault::FP_TRAPS.load(Relaxed) - t0.0,
            fault::FP_THROTTLES.load(Relaxed) - t0.1,
        )
    };
    let (base, _, _) = time(0x9fc0, true);
    let (storm, traps, throttles) = time(0x9f80, true);
    fault::set_fp_throttle(false);
    eprintln!(
        "mxcsr_storm: {N} iterations: FTZ|DAZ {base:?}, FTZ alone (throttled) {storm:?} ({:.1}x), {traps} traps, {throttles} throttles",
        storm.as_secs_f64() / base.as_secs_f64()
    );
    assert!(throttles >= 1, "the storm is throttled");
    assert!(
        traps <= fault::FP_TRAP_BURST * 4,
        "traps bounded once throttled ({traps})"
    );
    // unthrottled, 1e6 traps at ~5 us would take ~5 s
    assert!(
        storm < base * 20 + std::time::Duration::from_millis(50),
        "bounded slowdown: {storm:?} vs {base:?}"
    );
}
