//! x87 under 64-bit precision in generated code (x86-emulator.md 10.31): FADD/FSUB/FMUL
//! results rounded to 64 bits with the 80-bit value kept beside the double, compares of kept
//! values through their doubles, and FST/FSTP m32/m64 of kept values (80-bit ones and FILD m64
//! integers) rounded by RC. Some games run at PC = 64 (0.27 M
//! arithmetic, 0.15 M compares and 41 K FSTP m64 a run went to the helper, 10.28).
//!
//! - against Rosetta (golden data `tests/golden/x87_pc64.txt`) in the interpreter and the JIT,
//!   results stored as 80-bit values and through every narrowing store (the interpreter is
//!   exact: Rosetta's x87 agrees to the bit, C1 included);
//! - the JIT against the interpreter under every rounding control, PE masked and unmasked, the
//!   reserved PC = 01, and the whole double range;
//! - `pc64_ordinary_results_need_no_helper`: ordinary doubles at 64-bit precision, compared and
//!   stored, make no x87 helper call.

use std::sync::atomic::Ordering;
use vmmate_x86::Mode;
use vmmate_x86::fpx::Switch;
use vmmate_x86::jit::{Config, HELPER_PROFILE, helper_profile};
use vmmate_x86::state::{fl, reg};
use vmmate_x86::testkit::{self, Case, GoldenOracle, Rng, Snap};

/// Operand sets per run, bytes of results per set.
const SETS: usize = 16;
const SLOT: usize = 256;
const OPS: usize = 0x1000;
const OUT: usize = 0x2000;

/// The checked groups (each from and to an empty stack); `@n` is the next result slot of `n`
/// bytes. Operands per set at RSI: a (m64) +0, b +8, c +16, a32 (m32) +24, an integer (m64)
/// +32.
const GROUPS: &[&str] = &[
    // FMUL m64, FADDP, FMULP, FMUL ST(i), FSUBRP; the 80-bit results
    "fldl (%rsi); fmull 8(%rsi); fstpt @10; fnstsw @2; fnclex",
    "fldl (%rsi); fldl 8(%rsi); faddp; fstpt @10; fnstsw @2; fnclex",
    "fldl (%rsi); fldl 8(%rsi); fsubrp; fstpt @10; fnstsw @2; fnclex",
    "fldl 8(%rsi); fldl 16(%rsi); fldl (%rsi); fmul %st(2),%st; fmulp %st,%st(1); fstpt @10; \
     fstpt @10; fnstsw @2; fnclex",
    "fldl (%rsi); fadds 24(%rsi); fsubl 16(%rsi); fstpt @10; fnstsw @2; fnclex",
    // kept results through compares (unequal and equal doubles), FCOMI, stores of every kind
    "fldl (%rsi); fmull 8(%rsi); fldl (%rsi); fmull 8(%rsi); fcom %st(1); fnstsw @2; \
     fcomp %st(1); fnstsw @2; fcoml 16(%rsi); fnstsw @2; fucomi %st(0),%st; setb @1; sete @1; \
     fstpl @8; fnstsw @2; fnclex",
    "fldl (%rsi); fmull 8(%rsi); fldl 16(%rsi); fcomip %st(1),%st; setb @1; sete @1; setp @1; \
     fsts @4; fnstsw @2; fstl @8; fnstsw @2; fstpt @10; fnclex",
    "fldl (%rsi); faddl 8(%rsi); fld %st(0); fstps @4; fnstsw @2; fstpl @8; fnstsw @2; fnclex",
    // FILD m64 beyond 2^53 (a kept integer) through the narrowing stores
    "fildll 32(%rsi); fsts @4; fnstsw @2; fstl @8; fnstsw @2; fstpl @8; fnclex",
    // a chain: a kept operand in the next arithmetic (the interpreter's), then stored
    "fldl (%rsi); fmull 8(%rsi); faddl 16(%rsi); fstpl @8; fnstsw @2; fnclex",
];

fn snippet() -> String {
    let mut out = String::from(
        "fninit; fldcw (%rbx); mov $16,%ecx; lea 0x1000(%rbx),%rsi; lea 0x2000(%rbx),%rdi; 1: ",
    );
    let mut at = 0usize;
    for g in GROUPS {
        let mut s = String::new();
        let mut rest = *g;
        while let Some(k) = rest.find('@') {
            s.push_str(&rest[..k]);
            let n: usize = rest[k + 1..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse()
                .unwrap();
            s.push_str(&format!("{at}(%rdi)"));
            at += n;
            rest = &rest[k + 1 + n.to_string().len()..];
        }
        s.push_str(rest);
        out.push_str(&s);
        out.push_str("; ");
    }
    assert!(at <= SLOT, "{at} bytes of results");
    out.push_str(&format!(
        "add $40,%rsi; add ${SLOT},%rdi; dec %ecx; jnz 1b; xor %eax,%eax"
    ));
    out
}

fn code() -> Vec<u8> {
    testkit::assemble(&format!(
        ".globl _f\n_f:\n{}\n.globl _zz_end\n_zz_end:\n",
        snippet().replace("; ", "\n")
    ))
    .expect("assemble")
    .func("f")
    .to_vec()
}

/// A normal double with an exponent within +-`max_exp`, sometimes a power of two, a value
/// with a short significand (exact 64-bit products), or one next to another operand.
fn value(rng: &mut Rng, max_exp: u64) -> u64 {
    let sign = (rng.u64() & 1) << 63;
    let e = 1023 + rng.below(2 * max_exp + 1) - max_exp;
    let frac = match rng.below(8) {
        0 => 0,
        1 => rng.u64() & ((1 << 52) - 1) & !((1 << 30) - 1),
        2 => (1 << 52) - 1 - rng.below(4),
        _ => rng.u64() & ((1 << 52) - 1),
    };
    sign | e << 52 | frac
}

fn input(rng: &mut Rng, cw: u16, max_exp: u64) -> Vec<u8> {
    let mut data = vec![0u8; OUT + SLOT * SETS + 0x1000];
    data[0..2].copy_from_slice(&cw.to_le_bytes());
    for k in 0..SETS {
        let o = OPS + 40 * k;
        let a = value(rng, max_exp);
        // b: a's neighbour now and then (sums that cancel, products near a power of two)
        let b = match rng.below(6) {
            0 => a ^ rng.below(8),
            1 => (a ^ 1 << 63) ^ rng.below(4),
            _ => value(rng, max_exp),
        };
        let c = if rng.below(3) == 0 {
            a
        } else {
            value(rng, max_exp)
        };
        let a32 = (f64::from_bits(value(rng, max_exp.min(100))) as f32).to_bits();
        // an integer beyond 2^53 (kept by FILD m64), or an ordinary one
        let int: i64 = if rng.below(4) == 0 {
            rng.u64() as i64 >> rng.below(8)
        } else {
            (rng.u64() as i64 >> 11) | 1 << 53
        };
        data[o..o + 8].copy_from_slice(&a.to_le_bytes());
        data[o + 8..o + 16].copy_from_slice(&b.to_le_bytes());
        data[o + 16..o + 24].copy_from_slice(&c.to_le_bytes());
        data[o + 24..o + 28].copy_from_slice(&a32.to_le_bytes());
        data[o + 32..o + 40].copy_from_slice(&int.to_le_bytes());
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

fn locate(want: &[u8], got: &[u8]) -> String {
    match (OUT..OUT + SLOT * SETS).find(|&k| want[k] != got[k]) {
        Some(k) => format!(" (set {}, byte {})", (k - OUT) / SLOT, (k - OUT) % SLOT),
        None => String::new(),
    }
}

fn mxcsr_superset(want: &Snap, got: &mut Snap) {
    if got.mxcsr & want.mxcsr & 0x3f == want.mxcsr & 0x3f {
        got.mxcsr = (got.mxcsr & !0x3f) | (want.mxcsr & 0x3f);
    }
}

#[test]
fn pc64_matches_rosetta() {
    let _g = testkit::lock();
    let Some(mut oracle) = GoldenOracle::start("x87_pc64") else {
        eprintln!("SKIP: x86 oracle not available");
        return;
    };
    let code = code();
    let snap = snap();
    let mut failures = Vec::new();
    // PC = 64 under each rounding control
    for cw in [0x037fu16, 0x077f, 0x0b7f, 0x0f7f] {
        for seed in 1..=12u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ cw as u64);
            let data = input(&mut rng, cw, 40);
            let case = Case {
                name: "pc64",
                code: &code,
                data: &data,
                snap,
                flag_mask: fl::ARITH,
            };
            let want = oracle.run(&code, &data, &snap).expect("oracle");
            for (mname, mode) in [("interp", Mode::Interp), ("jit", Mode::Jit)] {
                let mut got = testkit::run_emulated(&case, mode, Config::default()).expect("run");
                mxcsr_superset(&want.0, &mut got.0);
                let d = testkit::diff(&want, &got, fl::ARITH);
                if !d.is_empty() {
                    failures.push(format!(
                        "cw {cw:#x} seed {seed} [{mname}]{}:\n{d}",
                        locate(&want.1, &got.1)
                    ));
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

#[test]
fn pc64_jit_matches_interpreter() {
    // the masked responses under every control word, unmasked ones included: the model of
    // Config::fp_exceptions off (with it on those words deliver #MF, which
    // tests/x87_exceptions.rs and exceptions_match_with_the_switch_on check)
    let base = Config {
        fp_exceptions: Switch::Off,
        ..Config::default()
    };
    let _g = testkit::lock();
    let code = code();
    let snap = snap();
    let mut failures = Vec::new();
    // every RC at PC = 64 and the reserved 01, PE unmasked, IE/OE/UE unmasked, 53 and 24 bits
    let cws = [
        0x037fu16, 0x077f, 0x0b7f, 0x0f7f, 0x017f, 0x0d7f, 0x035f, 0x037e, 0x0377, 0x036f, 0x027f,
        0x0e7f, 0x007f,
    ];
    for cw in cws {
        for base in arms(cw, base) {
            for seed in 1..=40u64 {
                let mut rng = Rng(seed.wrapping_mul(0x2545_f491_4f6c_dd1d) ^ (cw as u64) << 20);
                let data = input(&mut rng, cw, if seed % 3 == 0 { 1022 } else { 60 });
                let case = Case {
                    name: "pc64",
                    code: &code,
                    data: &data,
                    snap,
                    flag_mask: fl::ARITH,
                };
                let want = testkit::run_emulated(&case, Mode::Interp, base).expect("i");
                for (mname, cfg) in [
                    ("jit", base),
                    // the x87 switches (x86-emulator.md 10.43-10.44)
                    (
                        "jit-x87-pe-sticky",
                        Config {
                            x87_pe_sticky: true,
                            ..base
                        },
                    ),
                    (
                        "jit-x87-carry-vcache",
                        Config {
                            x87_carry: true,
                            x87_vcache: true,
                            ..base
                        },
                    ),
                    (
                        "jit-x87-carry-screen",
                        Config {
                            x87_carry: true,
                            x87_screen_run: true,
                            ..base
                        },
                    ),
                ] {
                    let mut got = testkit::run_emulated(&case, Mode::Jit, cfg).expect("j");
                    mxcsr_superset(&want.0, &mut got.0);
                    let d = testkit::diff(&want, &got, fl::ARITH);
                    if !d.is_empty() {
                        failures.push(format!(
                            "cw {cw:#x} seed {seed} [{mname}]{}:\n{d}",
                            locate(&want.1, &got.1)
                        ));
                    }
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

/// `src` with each `@` replaced by the next 8-byte slot at RDI, and the bytes of all slots.
fn slots(src: &str) -> (String, usize) {
    let (mut out, mut at) = (String::new(), 0);
    for part in src.split_inclusive('@') {
        match part.strip_suffix('@') {
            Some(text) => {
                out += &format!("{text}{at}(%rdi)");
                at += 8;
            }
            None => out += part,
        }
    }
    (out, at)
}

/// One pass over four doubles a, b, c and d at RSI, with a zero at 32; each `@` is the next 8-byte
/// result slot at RDI. No full-precision result is an operand of further arithmetic.
const MEASURES: &str = "fldl (%rsi); fmull 8(%rsi); fcoml 16(%rsi); fnstsw @; fsts @; fnstsw @; \
    fstpl @; fnstsw @; fnclex; \
    fldl (%rsi); faddl 8(%rsi); fldl 16(%rsi); fcompp; fnstsw @; fnclex; \
    fldl 24(%rsi); fldl 16(%rsi); fsub %st(1), %st; fcom %st(1); fnstsw @; fstps @; fnstsw @; \
    fstp %st(0); fnclex; \
    fldl 24(%rsi); fsubrl (%rsi); fldl 8(%rsi); fldl 16(%rsi); fmulp; fcom %st(1); fnstsw @; \
    fstpl @; fnstsw @; fstps @; fnstsw @; fnclex; \
    fldl (%rsi); fldl 24(%rsi); fadd %st, %st(1); fstp %st(0); fstl @; fcompl 8(%rsi); fnstsw @; \
    fnclex; \
    fldz; fldz; fcompp; fnstsw @; fldz; fcoml 32(%rsi); fnstsw @; fcompl 24(%rsi); fnstsw @; \
    fnclex";

/// Products, sums and differences of ordinary doubles at 64-bit precision, compared and stored. The
/// limit is what a run measured, no helper call in 2,048 passes. The operands come from fixed
/// seeds, so a call here is new; other operands may need one now and then.
#[test]
fn pc64_ordinary_results_need_no_helper() {
    const ROWS: usize = 128;
    let (pass, out) = slots(MEASURES);
    let src = format!(
        "fninit; fldcw (%rbx); mov ${ROWS}, %ecx; lea 0x1000(%rbx), %rsi; lea 0x3000(%rbx), %rdi; \
         1: {pass}; add $40, %rsi; add ${out}, %rdi; dec %ecx; jnz 1b; xor %eax, %eax"
    );
    let _g = testkit::lock();
    let code = testkit::assemble(&format!("_f:\n{}\n_zz_end:\n", src.replace("; ", "\n")))
        .expect("assemble")
        .func("f")
        .to_vec();
    HELPER_PROFILE.store(true, Ordering::SeqCst);
    let x87_helpers = || -> u64 {
        helper_profile()
            .iter()
            .filter(|e| e.0.starts_with("X87("))
            .map(|e| e.1)
            .sum()
    };
    let mut calls = 0;
    for cw in [0x037fu16, 0x0f7f] {
        for seed in 1..=8u64 {
            let mut rng = Rng(seed << 32 | cw as u64);
            let mut data = vec![0u8; 0x3000 + ROWS * out];
            data[..2].copy_from_slice(&cw.to_le_bytes());
            for k in 0..ROWS {
                for n in 0..4 {
                    let exp = 1023 - 20 + rng.below(41);
                    let v = rng.u64() & !(0x7ff << 52) | exp << 52;
                    data[0x1000 + 40 * k + 8 * n..][..8].copy_from_slice(&v.to_le_bytes());
                }
            }
            let mut snap = snap();
            snap.gpr[reg::RSP] = snap.gpr[reg::RBX] + 0xf00;
            let case = Case {
                name: "measures",
                code: &code,
                data: &data,
                snap,
                flag_mask: fl::ARITH,
            };
            let want = testkit::run_emulated(&case, Mode::Interp, Config::default()).expect("i");
            let before = x87_helpers();
            let mut got = testkit::run_emulated(&case, Mode::Jit, Config::default()).expect("jit");
            calls += x87_helpers() - before;
            mxcsr_superset(&want.0, &mut got.0);
            let d = testkit::diff(&want, &got, fl::ARITH);
            assert!(d.is_empty(), "cw {cw:#x} seed {seed}:\n{d}");
        }
    }
    eprintln!(
        "pc64 ordinary: {calls} helper calls in {} passes",
        16 * ROWS
    );
    assert_eq!(calls, 0, "{:?}", helper_profile());
}

/// Results just below a power of two (their double rounds up to it: the 64-bit significand
/// lies in the binade below) and exact 64-bit results: 2^k - 2^(k-60), 2^k - 3 * 2^(k-62), a
/// product of two 32-bit significands, under every RC; JIT and interpreter agree, no helper.
#[test]
fn pc64_below_a_power_of_two() {
    let _g = testkit::lock();
    let code = testkit::assemble(
        ".globl _f\n_f:\nfninit\nfldcw (%rbx)\nmov $8,%ecx\nlea 0x1000(%rbx),%rsi\n\
         lea 0x2000(%rbx),%rdi\n1:\nfldl (%rsi)\nfaddl 8(%rsi)\nfstpt (%rdi)\nfldl 8(%rsi)\n\
         fsubrl (%rsi)\nfstpt 10(%rdi)\nfldl (%rsi)\nfmull 8(%rsi)\nfstpt 20(%rdi)\n\
         fnstsw 30(%rdi)\nadd $16,%rsi\nadd $32,%rdi\ndec %ecx\njnz 1b\nxor %eax,%eax\n\
         .globl _zz_end\n_zz_end:\n",
    )
    .expect("assemble")
    .func("f")
    .to_vec();
    HELPER_PROFILE.store(true, Ordering::SeqCst);
    let x87_helpers = || -> u64 {
        helper_profile()
            .iter()
            .filter(|e| e.0.starts_with("X87("))
            .map(|e| e.1)
            .sum()
    };
    let pairs: [(f64, f64); 8] = [
        (1.0, -(2f64.powi(-60))),
        (-4.0, 3.0 * 2f64.powi(-60)),
        (2f64.powi(40), -(2f64.powi(-21))),
        (0.5, -(2f64.powi(-63))),
        (1.0, 2f64.powi(-60)),
        (
            f64::from_bits(0x3ff0_0000_8000_0001),
            f64::from_bits(0x3ff0_0001_0000_0001),
        ),
        (1.0 + 2f64.powi(-52), -(2f64.powi(-61))),
        (3.0, -(2f64.powi(-62))),
    ];
    for cw in [0x037fu16, 0x077f, 0x0b7f, 0x0f7f] {
        let mut data = vec![0u8; 0x3000];
        data[0..2].copy_from_slice(&cw.to_le_bytes());
        for (k, (a, b)) in pairs.iter().enumerate() {
            let o = 0x1000 + 16 * k;
            data[o..o + 8].copy_from_slice(&a.to_le_bytes());
            data[o + 8..o + 16].copy_from_slice(&b.to_le_bytes());
        }
        let case = Case {
            name: "pow2",
            code: &code,
            data: &data,
            snap: snap(),
            flag_mask: fl::ARITH,
        };
        let before = x87_helpers();
        let mut got = testkit::run_emulated(&case, Mode::Jit, Config::default()).expect("jit");
        let calls = x87_helpers() - before;
        let want = testkit::run_emulated(&case, Mode::Interp, Config::default()).expect("i");
        mxcsr_superset(&want.0, &mut got.0);
        let d = testkit::diff(&want, &got, fl::ARITH);
        assert!(d.is_empty(), "cw {cw:#x}:\n{d}");
        assert_eq!(calls, 0, "cw {cw:#x}: {:?}", helper_profile());
    }
}

/// A sum whose rounding error is far below the result (1e300 + 1e-300, 2^60 + 2^-1000) under
/// 64-bit precision: the scaled error would underflow, so the slow path takes it before any
/// host FP operation could raise UFC (MXCSR.UE) (review finding); the interpreter's result.
#[test]
fn pc64_tiny_error_leaves_mxcsr_alone() {
    let _g = testkit::lock();
    let code = testkit::assemble(
        ".globl _f\n_f:\nfninit\nfldcw (%rbx)\nfldl 8(%rbx)\nfaddl 16(%rbx)\nfstpt 0x100(%rbx)\n\
         fldl 24(%rbx)\nfsubl 32(%rbx)\nfstpt 0x110(%rbx)\nfnstsw 0x120(%rbx)\nxor %eax,%eax\n\
         .globl _zz_end\n_zz_end:\n",
    )
    .expect("assemble")
    .func("f")
    .to_vec();
    for cw in [0x037fu16, 0x0f7f] {
        let mut data = vec![0u8; 0x1000];
        data[0..2].copy_from_slice(&cw.to_le_bytes());
        for (o, v) in [
            (8usize, 1e300f64),
            (16, 1e-300),
            (24, 2f64.powi(60)),
            (32, 2f64.powi(-1000)),
        ] {
            data[o..o + 8].copy_from_slice(&v.to_le_bytes());
        }
        let case = Case {
            name: "tiny",
            code: &code,
            data: &data,
            snap: snap(),
            flag_mask: fl::ARITH,
        };
        let want = testkit::run_emulated(&case, Mode::Interp, Config::default()).expect("i");
        let mut got = testkit::run_emulated(&case, Mode::Jit, Config::default()).expect("j");
        assert_eq!(
            got.0.mxcsr & 0x11,
            0,
            "cw {cw:#x}: MXCSR {:#x}",
            got.0.mxcsr
        );
        mxcsr_superset(&want.0, &mut got.0);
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
