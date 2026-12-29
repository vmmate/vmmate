//! x87 fast paths with special operands (x86-emulator.md 10.27): infinities, quiet NaNs and
//! denormal memory operands in the arithmetic, loads, stores and compares, overflow and
//! division by zero with the exception masked, and FPREM/FPREM1. One game's i386 code
//! sent 1.5 M such instructions a minute to the interpreter helper (10.25), another its
//! FPREMs (0.2 M).
//!
//! - against Rosetta (golden data `tests/golden/x87_special.txt`) in the interpreter and the
//!   JIT, values in a range where the double registers agree with x87's 80-bit ones;
//! - the JIT against the interpreter under every control word (unmasked exceptions, directed
//!   rounding, 24-bit precision) and the whole double range (overflow, results beyond the
//!   double range);
//! - `masked_responses_need_no_helper`: special values with the exceptions masked, at 53-bit and
//!   24-bit precision, make no x87 helper call.

use std::sync::atomic::Ordering;
use vmmate_x86::Mode;
use vmmate_x86::fpx::Switch;
use vmmate_x86::jit::{Config, HELPER_PROFILE, helper_profile};
use vmmate_x86::state::{fl, reg};
use vmmate_x86::testkit::{self, Case, GoldenOracle, Rng, Snap};

/// 64 operand sets at data + 0x1000 (32 bytes: a and b as m64 at +0/+8, as m32 at +16/+20),
/// results and status words at data + 0x2000 (160-byte slots); the control word from data + 0.
const SPECIAL: &str = "fninit; fldcw (%rbx); mov $64,%ecx; lea 0x1000(%rbx),%rsi; lea 0x2000(%rbx),%rdi; \
    1: fldl (%rsi); fmull 8(%rsi); fstpl (%rdi); fnstsw 8(%rdi); fnclex; \
    fldl (%rsi); fldl 8(%rsi); faddp; fstpl 10(%rdi); fnstsw 18(%rdi); fnclex; \
    fldl (%rsi); fldl 8(%rsi); fmulp; fstpl 20(%rdi); fnstsw 28(%rdi); fnclex; \
    fldl 8(%rsi); fldl (%rsi); fmul %st(1),%st; fstpl 30(%rdi); fstp %st(0); fnstsw 38(%rdi); fnclex; \
    fldl (%rsi); fsubl 8(%rsi); fstpl 40(%rdi); fnstsw 48(%rdi); fnclex; \
    fldl (%rsi); fdivrl 8(%rsi); fstpl 50(%rdi); fnstsw 58(%rdi); fnclex; \
    flds 16(%rsi); fstpl 60(%rdi); fnstsw 68(%rdi); fnclex; \
    fldl (%rsi); fsts 70(%rdi); fnstsw 74(%rdi); fstpl 76(%rdi); fnstsw 84(%rdi); fnclex; \
    fldl (%rsi); fcoml 8(%rsi); fnstsw 86(%rdi); fnclex; fcoms 20(%rsi); fnstsw 88(%rdi); fnclex; fstp %st(0); \
    fldl 8(%rsi); fldl (%rsi); fucompp; fnstsw 90(%rdi); fnclex; \
    fldl 8(%rsi); fldl (%rsi); fcomp %st(1); fnstsw 92(%rdi); fstp %st(0); fnclex; \
    flds 16(%rsi); fadds 20(%rsi); fstpl 94(%rdi); fnstsw 102(%rdi); fnclex; \
    fldl 8(%rsi); fldl (%rsi); fprem1; fstpl 104(%rdi); fnstsw 112(%rdi); fstp %st(0); fnclex; \
    fldl 8(%rsi); fldl (%rsi); fprem; fstpl 114(%rdi); fnstsw 122(%rdi); fstp %st(0); fnclex; \
    fldl (%rsi); fldl 8(%rsi); fst %st(1); fstp %st(0); fstpl 124(%rdi); fnstsw 132(%rdi); fnclex; \
    fldl (%rsi); fdivl 8(%rsi); fstpl 134(%rdi); fnstsw 142(%rdi); fnclex; \
    flds 16(%rsi); fsubrs 20(%rsi); fstps 144(%rdi); fnstsw 148(%rdi); fnclex; \
    add $32,%rsi; add $160,%rdi; dec %ecx; jnz 1b; xor %eax,%eax";

/// (result offset, its status word's offset) of the arithmetic in SPECIAL whose result a real
/// x87 keeps with its 15-bit exponent until the store rounds it (see `mask_range_c1`).
const ARITH_SLOTS: [(usize, usize); 9] = [
    (0, 8),
    (10, 18),
    (20, 28),
    (30, 38),
    (40, 48),
    (50, 58),
    (94, 102),
    (134, 142),
    (144, 148),
];

/// As tests/x87.rs: a result beyond the double range is rounded by the x87 store that
/// follows, by the emulator in the arithmetic itself, so C1 after the store differs; it is
/// cleared in the status words whose result is infinite or tiny.
fn mask_range_c1(out: &mut [u8]) {
    for i in 0..64 {
        let base = 0x2000 + 160 * i;
        for (r, s) in ARITH_SLOTS {
            let v = if r == 144 {
                f32::from_le_bytes(out[base + r..base + r + 4].try_into().unwrap()) as f64
            } else {
                f64::from_le_bytes(out[base + r..base + r + 8].try_into().unwrap())
            };
            let tiny = if r == 144 {
                f32::MIN_POSITIVE as f64
            } else {
                f64::MIN_POSITIVE
            };
            if v.is_infinite() || v.abs() < tiny {
                out[base + s + 1] &= !0x02;
            }
        }
    }
}

/// A double rich in special values; normal ones with exponents within +-`max_exp`.
fn special64(rng: &mut Rng, max_exp: u64) -> u64 {
    let sign = (rng.u64() & 1) << 63;
    match rng.below(16) {
        0 | 1 => sign | 0x7ff0_0000_0000_0000,
        2 | 3 => sign | 0x7ff8_0000_0000_0000 | rng.below(1 << 51),
        4 => sign | 0x7ff0_0000_0000_0000 | (1 + rng.below((1 << 51) - 1)),
        5 | 6 => sign | (1 + rng.below((1 << 52) - 1)) >> rng.below(52),
        7 => sign,
        _ => {
            let e = 1023 + rng.below(2 * max_exp + 1) - max_exp;
            sign | rng.u64() & ((1 << 52) - 1) | e << 52
        }
    }
}

/// As `special64` for a float.
fn special32(rng: &mut Rng, max_exp: u64) -> u32 {
    let sign = (rng.u64() as u32 & 1) << 31;
    match rng.below(16) {
        0 | 1 => sign | 0x7f80_0000,
        2 | 3 => sign | 0x7fc0_0000 | rng.below(1 << 22) as u32,
        4 => sign | 0x7f80_0000 | (1 + rng.below((1 << 22) - 1)) as u32,
        5 | 6 => sign | ((1 + rng.below((1 << 23) - 1)) >> rng.below(23)) as u32,
        7 => sign,
        _ => {
            let e = 127 + rng.below(2 * max_exp.min(126) + 1) - max_exp.min(126);
            sign | (rng.u64() as u32 & 0x7f_ffff) | (e as u32) << 23
        }
    }
}

fn input(rng: &mut Rng, cw: u16, max_exp: u64) -> Vec<u8> {
    let mut data = vec![0u8; 0x5000];
    data[0..2].copy_from_slice(&cw.to_le_bytes());
    for k in 0..64 {
        let o = 0x1000 + 32 * k;
        let a = special64(rng, max_exp);
        // b near a now and then: remainders of every exponent difference, equal compares
        let b = if rng.below(4) == 0 {
            let e = (a >> 52 & 0x7ff) as i64 + rng.below(80) as i64 - 66;
            if (1..2047).contains(&e) {
                a & !(0x7ff << 52) | (e as u64) << 52 ^ rng.below(1 << 20)
            } else {
                a
            }
        } else {
            special64(rng, max_exp)
        };
        data[o..o + 8].copy_from_slice(&a.to_le_bytes());
        data[o + 8..o + 16].copy_from_slice(&b.to_le_bytes());
        data[o + 16..o + 20].copy_from_slice(&special32(rng, max_exp).to_le_bytes());
        data[o + 20..o + 24].copy_from_slice(&special32(rng, max_exp).to_le_bytes());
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

fn code() -> Vec<u8> {
    testkit::assemble(&format!(
        ".globl _f\n_f:\n{}\n.globl _zz_end\n_zz_end:\n",
        SPECIAL.replace("; ", "\n")
    ))
    .expect("assemble")
    .func("f")
    .to_vec()
}

/// The first differing operand set, for the report.
fn locate(data: &[u8], want: &[u8], got: &[u8]) -> String {
    let Some(k) = (0x2000..0x2000 + 160 * 64).find(|&k| want[k] != got[k]) else {
        return String::new();
    };
    let i = (k - 0x2000) / 160;
    let o = 0x1000 + 32 * i;
    let w = |o: usize| u64::from_le_bytes(data[o..o + 8].try_into().unwrap());
    let f = |o: usize| u32::from_le_bytes(data[o..o + 4].try_into().unwrap());
    format!(
        " (set {i}: a {:#018x} b {:#018x} a32 {:#010x} b32 {:#010x}; byte {})",
        w(o),
        w(o + 8),
        f(o + 16),
        f(o + 20),
        (k - 0x2000) % 160
    )
}

#[test]
fn special_operands_match_rosetta() {
    let _g = testkit::lock();
    let Some(mut oracle) = GoldenOracle::start("x87_special") else {
        eprintln!("SKIP: x86 oracle not available");
        return;
    };
    let code = code();
    let snap = snap();
    let mut failures = Vec::new();
    // all exceptions masked: 53-bit and 24-bit precision, and a directed rounding (the slow
    // path for most forms). Not 64-bit precision: the registers are doubles, so sums and
    // products differ from x87's 64-bit ones there (and C1 with them), the interpreter's
    // deviation; the JIT is checked against it under that control word below.
    for cw in [0x027fu16, 0x007f] {
        for seed in 1..=24u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ cw as u64);
            let data = input(&mut rng, cw, 60);
            let case = Case {
                name: "special",
                code: &code,
                data: &data,
                snap,
                flag_mask: fl::ARITH,
            };
            let mut want = oracle.run(&code, &data, &snap).expect("oracle");
            mask_range_c1(&mut want.1);
            for (mname, mode) in [("interp", Mode::Interp), ("jit", Mode::Jit)] {
                let mut got = testkit::run_emulated(&case, mode, Config::default()).expect("run");
                mask_range_c1(&mut got.1);
                // (the JIT's x87 arithmetic may add its flags to MXCSR: an accepted deviation)
                if mode == Mode::Jit {
                    got.0.mxcsr = (got.0.mxcsr & !0x3f) | (want.0.mxcsr & 0x3f);
                }
                let d = testkit::diff(&want, &got, fl::ARITH);
                if !d.is_empty() {
                    failures.push(format!(
                        "cw {cw:#x} seed {seed} [{mname}]{}:\n{d}",
                        locate(&data, &want.1, &got.1)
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
fn special_operands_jit_matches_interpreter() {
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
    // unmasked IE, DE, ZE, OE, UE, PE (each alone), directed rounding, 24-bit precision
    let cws = [
        0x037fu16, 0x027f, 0x007f, 0x037e, 0x037d, 0x037b, 0x0377, 0x036f, 0x035f, 0x067f, 0x0a7f,
        0x0e7f, 0x0062,
    ];
    for cw in cws {
        for base in arms(cw, base) {
            for seed in 1..=40u64 {
                let mut rng = Rng(seed.wrapping_mul(0x2545_f491_4f6c_dd1d) ^ (cw as u64) << 20);
                let data = input(&mut rng, cw, if seed % 2 == 0 { 1023 } else { 200 });
                let case = Case {
                    name: "special",
                    code: &code,
                    data: &data,
                    snap,
                    flag_mask: fl::ARITH,
                };
                let want = testkit::run_emulated(&case, Mode::Interp, base).expect("i");
                for (mname, cfg) in [
                    ("jit", base),
                    (
                        "jit-exact-de",
                        Config {
                            exact_de: true,
                            ..base
                        },
                    ),
                ] {
                    let mut got = testkit::run_emulated(&case, Mode::Jit, cfg).expect("jit");
                    if got.0.mxcsr & want.0.mxcsr & 0x3f == want.0.mxcsr & 0x3f {
                        got.0.mxcsr = (got.0.mxcsr & !0x3f) | (want.0.mxcsr & 0x3f);
                    }
                    let d = testkit::diff(&want, &got, fl::ARITH);
                    if !d.is_empty() {
                        failures.push(format!(
                            "cw {cw:#x} seed {seed} [{mname}]{}:\n{d}",
                            locate(&data, &want.1, &got.1)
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

/// One pass over a row of [`masked_row`] (RSI); each `@` is the next 8-byte result slot at RDI. Per
/// row: a special value (an infinity or a quiet NaN) at 0, an ordinary one at 8, both as floats at
/// 16 and 20, a denormal or a quiet NaN at 24 and as a float at 32, a float zero at 36, two large
/// numbers at 40 and 48, a dividend at 56 and a divisor at 64.
const MASKED: &str = "fldl 8(%rsi); fmull (%rsi); faddl 8(%rsi); fstpl @; fnstsw @; fnclex; \
    fldl (%rsi); fsubl 8(%rsi); fdivl 8(%rsi); fstps @; fnstsw @; fnclex; \
    flds 20(%rsi); fsubrs 16(%rsi); fdivrs 20(%rsi); fstpl @; fnstsw @; fnclex; \
    flds 20(%rsi); fdivs 16(%rsi); fadds 16(%rsi); fstps @; fnstsw @; fnclex; \
    fldl 8(%rsi); fldl (%rsi); fadd %st(1), %st; fmul %st, %st(1); fsubp; fstpl @; fnstsw @; \
    fnclex; \
    fldl (%rsi); fldl 8(%rsi); fdiv %st(1), %st; fdivrp; fstpl @; fnstsw @; fnclex; \
    flds 36(%rsi); fmull (%rsi); fstpl @; fnstsw @; fnclex; \
    fldl (%rsi); fldz; fmulp; fstps @; fnstsw @; fnclex; \
    fldl 24(%rsi); fstpl @; fnstsw @; flds 32(%rsi); fstpl @; fnstsw @; fnclex; \
    fldl (%rsi); fld %st(0); fsts @; fstl @; fst %st(1); fstp %st(0); fstps @; fnstsw @; \
    fldl (%rsi); fstp %st(0); fnclex; \
    fldl (%rsi); fcoml 8(%rsi); fnstsw @; fnclex; fldl 8(%rsi); fcom %st(1); fnstsw @; fnclex; \
    fucompp; fnstsw @; fnclex; \
    fldl 8(%rsi); fdivs 36(%rsi); fstpl @; fnstsw @; fnclex; \
    fldl 8(%rsi); fldz; fdivrp; fstps @; fnstsw @; fnclex; \
    fldl 64(%rsi); fldl 56(%rsi); fprem; fnstsw @; fstpl @; fldl 56(%rsi); fprem1; fnstsw @; \
    fstpl @; fstp %st(0); fnclex";

/// As MASKED: a product beyond the double range.
const TOO_LARGE: &str = "fldl 40(%rsi); fmull 48(%rsi); fstpl @; fnstsw @; fnclex";

/// Bytes per row of operands.
const ROW: usize = 72;

/// Row `k` of the operand table. The dividend's exponent runs from 4 below the divisor's to 59
/// above it.
fn masked_row(k: usize) -> [u8; ROW] {
    let special = [
        f64::INFINITY,
        f64::from_bits(0x7ff8_0000_0000_0000),
        f64::NEG_INFINITY,
        f64::from_bits(0xfffc_5a00_c000_0000),
        f64::from_bits(0x7ff8_0123_4567_89ab),
    ][k % 5];
    let ordinary = [1.5, -0.1, 1.0e6, -7.25e-3, 98.6, 3.0, -2.54][k % 7];
    let small = [
        5.0e-324,
        f64::from_bits(0x7ff9_0000_0000_0001),
        -1.0e-310,
        f64::from_bits(0x000f_ffff_ffff_ffff),
    ][k % 4];
    let small32 = [
        f32::from_bits(1),
        f32::from_bits(0x807f_ffff),
        f32::from_bits(0x7fc1_2345),
    ][k % 3];
    let sign = if k.is_multiple_of(2) { 1.0 } else { -1.0 };
    let dividend = sign * (1.0 + k as f64 / 67.0) * 2f64.powi(k as i32 - 4);
    let mut row = [0u8; ROW];
    for (at, v) in [
        (0, special),
        (8, ordinary),
        (24, small),
        (40, sign * 1.7e200),
        (48, 3.1e150 * (k + 1) as f64),
        (56, dividend),
        (64, 1.0 + (k * 29 % 64) as f64 / 65.0),
    ] {
        row[at..at + 8].copy_from_slice(&v.to_le_bytes());
    }
    for (at, v) in [(16, special as f32), (20, ordinary as f32), (32, small32)] {
        row[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    row
}

/// Infinities, quiet NaNs, denormals, zero divisors and remainders with the exceptions masked: the
/// interpreter's results without its helper.
#[test]
fn masked_responses_need_no_helper() {
    masked(MASKED, 0);
}

/// A product beyond the double range is the interpreter's, and so is the store of the value it
/// keeps: two helper calls at most.
#[test]
fn too_large_products_match_the_interpreter() {
    masked(TOO_LARGE, 2);
}

/// Runs `pass` over 64 rows, with at most `per_row` helper calls each.
fn masked(pass: &str, per_row: u64) {
    const ROWS: usize = 64;
    let (row, out) = slots(pass);
    let src = format!(
        "fninit; fldcw (%rbx); mov ${ROWS}, %ecx; lea 0x1000(%rbx), %rsi; lea 0x3000(%rbx), %rdi; \
         1: {row}; add ${ROW}, %rsi; add ${out}, %rdi; dec %ecx; jnz 1b; xor %eax, %eax"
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
    let off = Config {
        fp_exceptions: Switch::Off,
        ..Config::default()
    };
    for cw in [0x027fu16, 0x007f] {
        let mut data = vec![0u8; 0x3000 + ROWS * out];
        data[..2].copy_from_slice(&cw.to_le_bytes());
        for k in 0..ROWS {
            data[0x1000 + k * ROW..][..ROW].copy_from_slice(&masked_row(k));
        }
        let mut snap = snap();
        snap.gpr[reg::RSP] = snap.gpr[reg::RBX] + 0xf00;
        let case = Case {
            name: "masked",
            code: &code,
            data: &data,
            snap,
            flag_mask: fl::ARITH,
        };
        for cfg in arms(cw, off) {
            let want = testkit::run_emulated(&case, Mode::Interp, cfg).expect("interp");
            let before = x87_helpers();
            let mut got = testkit::run_emulated(&case, Mode::Jit, cfg).expect("jit");
            let calls = x87_helpers() - before;
            assert!(
                calls <= per_row * ROWS as u64,
                "cw {cw:#x}: {calls} helper calls: {:?}",
                helper_profile()
            );
            let (g, w) = (got.0.mxcsr & 0x3f, want.0.mxcsr & 0x3f);
            assert_eq!(g & w, w, "cw {cw:#x}: an MXCSR flag is missing");
            got.0.mxcsr = got.0.mxcsr & !0x3f | w;
            let at = (0x3000..data.len())
                .find(|&k| want.1[k] != got.1[k])
                .map(|k| ((k - 0x3000) / out, (k - 0x3000) % out / 8));
            let d = testkit::diff(&want, &got, fl::ARITH);
            assert!(d.is_empty(), "cw {cw:#x}, (row, slot) {at:?}:\n{d}");
        }
    }
}

/// The helper profile's per-thread site table is bounded (emu-perf review): 5000 helper sites
/// (FNOPs, each its own call site) run twice fold into the shared table past its cap, and
/// every call is still counted once.
#[test]
fn helper_profile_counts_past_the_site_cap() {
    let _g = testkit::lock();
    let code = testkit::assemble(
        ".globl _f\n_f:\nmov $2,%ecx\n1:\n.rept 5000\nfnop\n.endr\ndec %ecx\njnz 1b\n\
         xor %eax,%eax\n.globl _zz_end\n_zz_end:\n",
    )
    .expect("assemble")
    .func("f")
    .to_vec();
    HELPER_PROFILE.store(true, Ordering::SeqCst);
    let fnops = || -> u64 {
        helper_profile()
            .iter()
            .filter(|e| e.0.starts_with("X87(464)"))
            .map(|e| e.1)
            .sum()
    };
    let data = vec![0u8; 0x1000];
    let case = Case {
        name: "fnops",
        code: &code,
        data: &data,
        snap: snap(),
        flag_mask: fl::ARITH,
    };
    for _ in 0..2 {
        let before = fnops();
        testkit::run_emulated(&case, Mode::Jit, Config::default()).expect("jit");
        assert_eq!(fnops() - before, 10_000);
    }
}

/// Infinite operands on the fast paths raise no host flag that would show in MXCSR (FPSR holds
/// MXCSR's flags while generated code runs; emu-next review): inf * 2, inf + 2, a quiet NaN's
/// arithmetic, compares and moves leave MXCSR.IE clear, and so do sums that overflow.
#[test]
fn special_operands_leave_mxcsr_alone() {
    let _g = testkit::lock();
    let code = testkit::assemble(
        ".globl _f\n_f:\nfninit\nfldcw (%rbx)\nfldl 8(%rbx)\nfmull 16(%rbx)\nfaddl 16(%rbx)\n\
         fldl 24(%rbx)\nfmul %st(1),%st\nfaddp\nfldl 16(%rbx)\nfdivp\nfstpl 32(%rbx)\n\
         fldl 24(%rbx)\nfcoml 16(%rbx)\nfstpl 40(%rbx)\nflds 48(%rbx)\nfstps 52(%rbx)\n\
         fldcw 2(%rbx)\nfldl 56(%rbx)\nfaddl 56(%rbx)\nfstpl 64(%rbx)\nfldl 56(%rbx)\n\
         fchs\nfsubl 56(%rbx)\nfstpl 64(%rbx)\nfldcw 4(%rbx)\nfldl 72(%rbx)\nfaddl 80(%rbx)\n\
         fstpl 88(%rbx)\nfldcw 2(%rbx)\nfldl 8(%rbx)\nfmull 96(%rbx)\nfstpl 104(%rbx)\n\
         fldl 8(%rbx)\nfsubl 8(%rbx)\nfstpl 112(%rbx)\nxor %eax,%eax\n.globl _zz_end\n_zz_end:\n",
    )
    .expect("assemble")
    .func("f")
    .to_vec();
    let mut data = vec![0u8; 0x1000];
    data[0..2].copy_from_slice(&0x027fu16.to_le_bytes());
    data[8..16].copy_from_slice(&f64::INFINITY.to_le_bytes());
    data[16..24].copy_from_slice(&2.0f64.to_le_bytes());
    data[24..32].copy_from_slice(&0x7ff8_0000_0000_1234u64.to_le_bytes());
    data[48..52].copy_from_slice(&0x7fc0_0042u32.to_le_bytes());
    // overflowing sums (OE masked): DBL_MAX + DBL_MAX, -DBL_MAX - DBL_MAX, and under 24-bit
    // precision a double that rounds up into infinity (emu-next delta review: TwoSum's
    // inf - inf raised the host's IOC)
    data[2..4].copy_from_slice(&0x027fu16.to_le_bytes());
    data[4..6].copy_from_slice(&0x007fu16.to_le_bytes());
    data[56..64].copy_from_slice(&f64::MAX.to_le_bytes());
    data[72..80].copy_from_slice(&0x7fef_ffff_f000_0000u64.to_le_bytes());
    data[80..88].copy_from_slice(&0.0f64.to_le_bytes());
    // invalid operations with IE masked: inf * 0 and inf - inf (second delta review)
    data[96..104].copy_from_slice(&0.0f64.to_le_bytes());
    let case = Case {
        name: "mxcsr",
        code: &code,
        data: &data,
        snap: snap(),
        flag_mask: fl::ARITH,
    };
    let want = testkit::run_emulated(&case, Mode::Interp, Config::default()).expect("interp");
    let got = testkit::run_emulated(&case, Mode::Jit, Config::default()).expect("jit");
    // no IE: the interpreter raises none here. The overflowing sums may add OE|PE (the
    // documented deviation: the x87 status word has them too), nothing else.
    let (g, w) = (got.0.mxcsr & 0x3f, want.0.mxcsr & 0x3f);
    assert_eq!(
        g & !(w | 0x28),
        0,
        "jit mxcsr flags {g:#x}, interpreter {w:#x}"
    );
    let mut got = got;
    got.0.mxcsr = (got.0.mxcsr & !0x3f) | w;
    let d = testkit::diff(&want, &got, fl::ARITH);
    assert!(d.is_empty(), "{d}");
}

/// Signalling NaNs never reach a host FP instruction on the fast paths (emu-3 delta review,
/// x86-emulator.md 10.28 "Open"): FLD m32/m64, FADD/FMUL m64, FCOM m32/m64 of an SNaN in
/// memory, FST/FSTP ST(i) and FCOM/FUCOMI ST(i) of an SNaN in a register (kept, from FLD m80)
/// raise the x87's IE (masked) as the interpreter does and leave MXCSR.IE clear.
#[test]
fn signalling_nans_leave_mxcsr_alone() {
    let _g = testkit::lock();
    let code = testkit::assemble(
        ".globl _f\n_f:\nfninit\nfldcw (%rbx)\nfldl 8(%rbx)\nfstpl 0x100(%rbx)\nflds 16(%rbx)\n\
         fstpl 0x108(%rbx)\nfld1\nfaddl 8(%rbx)\nfmull 8(%rbx)\nfcoms 16(%rbx)\nfcoml 8(%rbx)\n\
         fstpl 0x110(%rbx)\nfnstsw 0x118(%rbx)\nfnclex\nfldt 32(%rbx)\nfld1\nfst %st(1)\n\
         fstp %st(0)\nfldt 32(%rbx)\nfst %st(0)\nfcom %st(1)\nfucomi %st(1),%st\nfstp %st(2)\n\
         fstpl 0x120(%rbx)\nfnstsw 0x128(%rbx)\nfstpl 0x130(%rbx)\nxor %eax,%eax\n\
         .globl _zz_end\n_zz_end:\n",
    )
    .expect("assemble")
    .func("f")
    .to_vec();
    for cw in [0x027fu16, 0x037f] {
        let mut data = vec![0u8; 0x1000];
        data[0..2].copy_from_slice(&cw.to_le_bytes());
        data[8..16].copy_from_slice(&0x7ff4_0000_0000_1234u64.to_le_bytes());
        data[16..20].copy_from_slice(&0x7fa0_0042u32.to_le_bytes());
        // an 80-bit signalling NaN (kept beside its double)
        data[32..40].copy_from_slice(&0xa000_0000_0000_0001u64.to_le_bytes());
        data[40..42].copy_from_slice(&0x7fffu16.to_le_bytes());
        let case = Case {
            name: "snan",
            code: &code,
            data: &data,
            snap: snap(),
            flag_mask: fl::ARITH,
        };
        let want = testkit::run_emulated(&case, Mode::Interp, Config::default()).expect("i");
        let got = testkit::run_emulated(&case, Mode::Jit, Config::default()).expect("jit");
        assert_eq!(
            got.0.mxcsr & 1,
            0,
            "cw {cw:#x}: MXCSR.IE {:#x}",
            got.0.mxcsr
        );
        assert_eq!(want.0.mxcsr & 1, 0);
        let mut got = got;
        got.0.mxcsr = (got.0.mxcsr & !0x3f) | (want.0.mxcsr & 0x3f);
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
