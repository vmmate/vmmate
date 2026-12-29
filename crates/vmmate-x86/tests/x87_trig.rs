//! FSIN, FCOS, FSINCOS and FPTAN in generated code (x86-emulator.md 10.31): the JIT computes
//! crate::x87::trig's kernel natively, so its results equal the interpreter's to the bit.
//!
//! - against Rosetta (golden data `tests/golden/x87_trig.txt`) within an ulp (the kernel is
//!   within 0.85 ulp of the exact values; Rosetta's x87 is within about one), status words
//!   exact but for C1 (the x87 sets it by the rounding direction, the emulator clears it);
//! - the JIT against the interpreter, exactly, under several control words (PE and IE
//!   unmasked, 24- and 64-bit precision, a directed RC) over operands in and outside the
//!   kernel's range, zeros, denormals, NaNs, infinities, values beyond 2^63, a full stack and
//!   kept 80-bit values;
//! - in-range operands, zeros and tiny ones make no x87 helper call.

use std::sync::atomic::Ordering;
use vmmate_x86::Mode;
use vmmate_x86::fpx::Switch;
use vmmate_x86::jit::{Config, HELPER_PROFILE, helper_profile};
use vmmate_x86::state::{fl, reg};
use vmmate_x86::testkit::{self, Case, GoldenOracle, Rng, Snap};

/// 64 operands (m64) at data + 0x1000, results at data + 0x2000 in 48-byte slots: sin, its
/// status word, cos, sw, FSINCOS' sin and cos, sw, FPTAN's tan and 1.0 (or what the stack
/// holds), sw. The control word from data + 0.
const TRIG: &str = "fninit; fldcw (%rbx); mov $64,%ecx; lea 0x1000(%rbx),%rsi; lea 0x2000(%rbx),%rdi; \
    1: fldl (%rsi); fsin; fstpl (%rdi); fnstsw 8(%rdi); fnclex; \
    fldl (%rsi); fcos; fstpl 10(%rdi); fnstsw 18(%rdi); fnclex; \
    fldl (%rsi); fsincos; fstpl 20(%rdi); fstpl 28(%rdi); fnstsw 36(%rdi); fnclex; \
    fldl (%rsi); fptan; fstpl 38(%rdi); fnstsw 46(%rdi); fstpl 48(%rdi); fnclex; \
    add $8,%rsi; add $56,%rdi; dec %ecx; jnz 1b; xor %eax,%eax";

/// Offsets of the f64 results and of the status words in a 56-byte slot.
const RESULTS: [usize; 6] = [0, 10, 20, 28, 38, 48];
const STATUS: [usize; 4] = [8, 18, 36, 46];

/// An operand: `wide` adds values outside the kernel's range (beyond 2^40 and 2^63, NaNs,
/// infinities: the interpreter's libm, whose reduction is not the x87's beyond 2^40) to the
/// in-range, near-multiple-of-pi/2, tiny, zero and denormal ones.
fn operand(rng: &mut Rng, wide: bool) -> u64 {
    let sign = (rng.u64() & 1) << 63;
    let frac = rng.u64() & ((1 << 52) - 1);
    match rng.below(if wide { 17 } else { 13 }) {
        0..=4 => sign | (1023 - 27 + rng.below(46)) << 52 | frac,
        12 => sign | (1023 + 19 + rng.below(21)) << 52 | frac,
        5 | 6 => {
            let k = rng.below(300_000) as f64;
            (k * std::f64::consts::FRAC_PI_2)
                .to_bits()
                .wrapping_add(rng.below(9))
                .wrapping_sub(4)
        }
        7 => sign | (1023 - 27 + rng.below(4)) << 52 | frac,
        8 => sign | (1023 - 60 - rng.below(900)) << 52 | frac,
        9 => sign,
        10 => sign | frac >> rng.below(52),
        11 => sign | (1023 + rng.below(3)) << 52 | frac,
        13 => sign | (1023 + 40 + rng.below(24)) << 52 | frac,
        14 => sign | (1023 + 63 + rng.below(200)) << 52 | frac,
        15 => sign | 0x7ff8_0000_0000_0000 | frac >> 1,
        _ => sign | 0x7ff0_0000_0000_0000,
    }
}

fn input(rng: &mut Rng, cw: u16, wide: bool) -> Vec<u8> {
    let mut data = vec![0u8; 0x5000];
    data[0..2].copy_from_slice(&cw.to_le_bytes());
    for k in 0..64 {
        let o = 0x1000 + 8 * k;
        data[o..o + 8].copy_from_slice(&operand(rng, wide).to_le_bytes());
    }
    data
}

fn snap() -> Snap {
    let w = testkit::window();
    let mut s = Snap::default();
    s.gpr[reg::RBX] = w.data;
    s.gpr[reg::RSP] = w.data + 0x4f00;
    s.rflags = 0x202;
    s.mxcsr = 0x1f80;
    s
}

fn func(src: &str) -> Vec<u8> {
    testkit::assemble(&format!(
        ".globl _f\n_f:\n{}\n.globl _zz_end\n_zz_end:\n",
        src.replace("; ", "\n")
    ))
    .expect("assemble")
    .func("f")
    .to_vec()
}

fn f64_at(d: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(d[o..o + 8].try_into().unwrap())
}

fn ulps(a: u64, b: u64) -> u64 {
    let (x, y) = (f64::from_bits(a), f64::from_bits(b));
    if x.is_nan() && y.is_nan() {
        return 0;
    }
    if (a ^ b) >> 63 != 0 {
        return if x == y { 0 } else { u64::MAX };
    }
    a.abs_diff(b)
}

/// The JIT's x87 code leaves inexact host flags in MXCSR (FPSR), as the helper's libm did:
/// keep the expected flags when the JIT's include them.
fn mxcsr_as(got: &mut Snap, want: &Snap) {
    if got.mxcsr & want.mxcsr & 0x3f == want.mxcsr & 0x3f {
        got.mxcsr = (got.mxcsr & !0x3f) | (want.mxcsr & 0x3f);
    }
}

#[test]
fn trig_matches_rosetta() {
    let _g = testkit::lock();
    let Some(mut oracle) = GoldenOracle::start("x87_trig") else {
        eprintln!("SKIP: x86 oracle not available");
        return;
    };
    let code = func(TRIG);
    let snap = snap();
    let mut failures = Vec::new();
    let mut worst = 0;
    for cw in [0x027fu16, 0x037f] {
        for seed in 1..=16u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ cw as u64);
            let data = input(&mut rng, cw, false);
            let case = Case {
                name: "trig",
                code: &code,
                data: &data,
                snap,
                flag_mask: fl::ARITH,
            };
            let want = oracle.run(&code, &data, &snap).expect("oracle");
            for (mname, mode) in [("interp", Mode::Interp), ("jit", Mode::Jit)] {
                let got = testkit::run_emulated(&case, mode, Config::default()).expect("run");
                for i in 0..64 {
                    let base = 0x2000 + 56 * i;
                    let x = f64::from_bits(f64_at(&data, 0x1000 + 8 * i));
                    for r in RESULTS {
                        let (a, b) = (f64_at(&want.1, base + r), f64_at(&got.1, base + r));
                        let u = ulps(a, b);
                        worst = worst.max(u);
                        if u > 1 {
                            failures.push(format!(
                                "cw {cw:#x} seed {seed} [{mname}] x {x:e} ({:#x}) +{r}: {:e} vs {:e}\n",
                                x.to_bits(),
                                f64::from_bits(a),
                                f64::from_bits(b)
                            ));
                        }
                    }
                    for st in STATUS {
                        // C1 (0x200) is the rounding direction on the x87, cleared here
                        let sw = |d: &[u8]| u16::from_le_bytes([d[base + st], d[base + st + 1]]);
                        let (a, b) = (sw(&want.1) & !0x200, sw(&got.1) & !0x200);
                        if a != b {
                            failures.push(format!(
                                "cw {cw:#x} seed {seed} [{mname}] x {x:e}: status +{st} {a:#06x} vs {b:#06x}\n"
                            ));
                        }
                    }
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} mismatches (worst {worst} ulps):\n{}",
        failures.len(),
        failures[..failures.len().min(12)].join("")
    );
}

#[test]
fn trig_jit_matches_interpreter() {
    // the masked responses under every control word, unmasked ones included: the model of
    // Config::fp_exceptions off (with it on those words deliver #MF, which
    // tests/x87_exceptions.rs and exceptions_match_with_the_switch_on check)
    let base = Config {
        fp_exceptions: Switch::Off,
        ..Config::default()
    };
    let _g = testkit::lock();
    let code = func(TRIG);
    let snap = snap();
    let mut failures = Vec::new();
    // masked; 64- and 24-bit precision; RC down and toward zero; PE, IE, DE unmasked
    for cw in [
        0x027fu16, 0x037f, 0x007f, 0x067f, 0x0f7f, 0x035f, 0x037e, 0x037d,
    ] {
        for base in arms(cw, base) {
            for seed in 1..=40u64 {
                let mut rng = Rng(seed.wrapping_mul(0x2545_f491_4f6c_dd1d) ^ (cw as u64) << 20);
                let data = input(&mut rng, cw, true);
                let case = Case {
                    name: "trig",
                    code: &code,
                    data: &data,
                    snap,
                    flag_mask: fl::ARITH,
                };
                let want = testkit::run_emulated(&case, Mode::Interp, base).expect("i");
                let mut got = testkit::run_emulated(&case, Mode::Jit, base).expect("j");
                mxcsr_as(&mut got.0, &want.0);
                let d = testkit::diff(&want, &got, fl::ARITH);
                if !d.is_empty() {
                    failures.push(format!("cw {cw:#x} seed {seed}:\n{d}"));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures[..failures.len().min(6)].join("")
    );
}

/// A full stack (FSINCOS and FPTAN push), a kept 80-bit value in ST(0) (FLD m80 of a value
/// no double holds), an empty ST(0): the slow path, the same state as the interpreter.
const EDGES: &str = "fninit; fldcw (%rbx); fldl 8(%rbx); fldl 8(%rbx); fldl 8(%rbx); fldl 8(%rbx); \
    fldl 8(%rbx); fldl 8(%rbx); fldl 8(%rbx); fldl 8(%rbx); fsincos; fnstsw 0x100(%rbx); fnclex; \
    fptan; fnstsw 0x102(%rbx); fnclex; fsin; fnstsw 0x104(%rbx); fnsave 0x200(%rbx); \
    fninit; fldt 16(%rbx); fsin; fstpl 0x108(%rbx); fldt 16(%rbx); fsincos; fstpl 0x110(%rbx); \
    fstpl 0x118(%rbx); fnstsw 0x120(%rbx); fnclex; fsin; fnstsw 0x122(%rbx); fcos; fptan; \
    fnsave 0x300(%rbx); xor %eax,%eax";

#[test]
fn trig_edges_jit_matches_interpreter() {
    let _g = testkit::lock();
    let code = func(EDGES);
    let snap = snap();
    for cw in [0x027fu16, 0x037f, 0x035f] {
        let mut data = vec![0u8; 0x5000];
        data[0..2].copy_from_slice(&cw.to_le_bytes());
        data[8..16].copy_from_slice(&0.75f64.to_le_bytes());
        // 0.75 + 2^-63: an 80-bit value no double holds
        data[16..24].copy_from_slice(&0xc000_0000_0000_0001u64.to_le_bytes());
        data[24..26].copy_from_slice(&0x3ffeu16.to_le_bytes());
        let case = Case {
            name: "edges",
            code: &code,
            data: &data,
            snap,
            flag_mask: fl::ARITH,
        };
        let want = testkit::run_emulated(&case, Mode::Interp, Config::default()).expect("i");
        let mut got = testkit::run_emulated(&case, Mode::Jit, Config::default()).expect("j");
        mxcsr_as(&mut got.0, &want.0);
        let d = testkit::diff(&want, &got, fl::ARITH);
        assert!(d.is_empty(), "cw {cw:#x}:\n{d}");
    }
}

/// FSIN, FCOS, FSINCOS and FPTAN (x86-emulator.md 10.28) with in-range,
/// tiny and zero operands, under 53- and 64-bit precision and RC = chop: no helper call.
#[test]
fn trig_skips_the_helper() {
    let _g = testkit::lock();
    let code = func(TRIG);
    let snap = snap();
    HELPER_PROFILE.store(true, Ordering::SeqCst);
    let x87_helpers = || -> u64 {
        helper_profile()
            .iter()
            .filter(|e| e.0.starts_with("X87("))
            .map(|e| e.1)
            .sum()
    };
    for cw in [0x027fu16, 0x037f, 0x0f7f, 0x007f] {
        let mut rng = Rng(0x7472_6967 ^ cw as u64);
        let mut data = vec![0u8; 0x5000];
        data[0..2].copy_from_slice(&cw.to_le_bytes());
        for k in 0..64 {
            let v = match k % 8 {
                0 => 0,
                1 => 1u64 << 63,
                2 => 0x3c00_0000_0000_0000 | rng.below(1 << 52),
                3 => 1 + rng.below(1 << 51),
                _ => (rng.u64() & 1) << 63 | (1023 - 27 + rng.below(46)) << 52 | rng.below(1 << 52),
            };
            data[0x1000 + 8 * k..0x1008 + 8 * k].copy_from_slice(&v.to_le_bytes());
        }
        let case = Case {
            name: "trig",
            code: &code,
            data: &data,
            snap,
            flag_mask: fl::ARITH,
        };
        let before = x87_helpers();
        let mut got = testkit::run_emulated(&case, Mode::Jit, Config::default()).expect("jit");
        assert_eq!(
            x87_helpers(),
            before,
            "cw {cw:#x}: x87 helper calls {:?}",
            helper_profile()
        );
        let want = testkit::run_emulated(&case, Mode::Interp, Config::default()).expect("i");
        mxcsr_as(&mut got.0, &want.0);
        let d = testkit::diff(&want, &got, fl::ARITH);
        assert!(d.is_empty(), "cw {cw:#x}:\n{d}");
    }
}

/// The configurations a sweep runs control word `cw` under: Config::fp_exceptions off (the masked
/// responses under every word, `off`) and, where the word masks every class, the shipping
/// default (the switch on).
fn arms(cw: u16, off: Config) -> Vec<Config> {
    if cw & 0x3f == 0x3f {
        vec![off, Config::default()]
    } else {
        vec![off]
    }
}
