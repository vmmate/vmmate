//! Exact x87 arithmetic (x86-emulator.md 10.28): every precision control (24, 53 and 64
//! bits) and rounding control, the 15-bit exponent range, exact values kept in registers the
//! doubles cannot hold (64-bit results, FLD constants, FILD m64 beyond 2^53), FCOMI and the
//! directed-rounding fast paths.
//!
//! - against Rosetta (golden data `tests/golden/x87_exact.txt`) in the interpreter and the
//!   JIT, results stored as 80-bit values (FSTP m80), so a 64-bit result is compared whole;
//! - the JIT against the interpreter under every control word, unmasked exceptions too, and
//!   the whole double range;
//! - exact results under 64-bit precision make no x87 helper call;
//! - Wine's VarCyFromR8 (64-bit precision, FMUL m64 + FISTP m64: vartype.c:3264/3363).
//! - `directed_rounding_needs_no_helper`: the four operations, integer loads, stores and compares
//!   in every rounding mode, at 24-bit and 53-bit precision, make no x87 helper call.

use std::sync::atomic::Ordering;
use vmmate_x86::Mode;
use vmmate_x86::fpx::Switch;
use vmmate_x86::jit::{Config, HELPER_PROFILE, helper_profile};
use vmmate_x86::state::{fl, reg};
use vmmate_x86::testkit::{self, Case, GoldenOracle, Rng, Snap};

/// Operand sets per run.
const SETS: usize = 16;
/// Bytes of results per set.
const SLOT: usize = 512;
const OPS: usize = 0x1000;
const OUT: usize = 0x2000;

/// The checked groups: each starts and ends with an empty stack. `@n` is the next result
/// slot of `n` bytes (offsets assigned by [`snippet`]). Operands per set at RSI: a (m64) +0,
/// b (m64) +8, a32 +16, b32 +20, an integer (m64) +24, 10000.0 (m64) +32.
const GROUPS: &[&str] = &[
    // the six arithmetic forms with an m64 operand
    "fldl (%rsi); faddl 8(%rsi); fstpt @10; fnstsw @2; fnclex",
    "fldl (%rsi); fsubl 8(%rsi); fstpt @10; fnstsw @2; fnclex",
    "fldl (%rsi); fsubrl 8(%rsi); fstpt @10; fnstsw @2; fnclex",
    "fldl (%rsi); fmull 8(%rsi); fstpt @10; fnstsw @2; fnclex",
    "fldl (%rsi); fdivl 8(%rsi); fstpt @10; fnstsw @2; fnclex",
    "fldl (%rsi); fdivrl 8(%rsi); fstpt @10; fnstsw @2; fnclex",
    // m32 operands, narrowing stores
    "flds 16(%rsi); fmuls 20(%rsi); fstpt @10; fnstsw @2; fnclex",
    "flds 16(%rsi); fadds 20(%rsi); fsubs 16(%rsi); fsts @4; fnstsw @2; fstpl @8; fnstsw @2; fnclex",
    "fldl (%rsi); fstps @4; fnstsw @2; fnclex",
    // register forms and FSQRT
    "fldl (%rsi); fldl 8(%rsi); fmul %st(1),%st; fadd %st(1),%st; fstpt @10; fstpt @10; fnstsw @2; fnclex",
    "fldl (%rsi); fldl 8(%rsi); fdivrp; fabs; fsqrt; fstpt @10; fnstsw @2; fnclex",
    // a kept (64-bit or out-of-range) value through every consumer
    "fldl (%rsi); fdivl 8(%rsi); fldl 8(%rsi); fmul %st(1),%st; fsubl (%rsi); fstpt @10; fnstsw @2; \
     fstl @8; fnstsw @2; fsts @4; fnstsw @2; fistl @4; fnstsw @2; fistpll @8; fnstsw @2; fnclex",
    "fldl (%rsi); fdivl 8(%rsi); frndint; fstpt @10; fnstsw @2; fnclex",
    "fldl (%rsi); fdivl 8(%rsi); fld %st(0); fchs; fxch %st(1); fabs; fstpt @10; fstpt @10; fnstsw @2; fnclex",
    "fldl (%rsi); fdivl 8(%rsi); fmull 8(%rsi); fldl (%rsi); fucomip %st(1),%st; setb @1; sete @1; \
     setp @1; fcoml (%rsi); fnstsw @2; fstp %st(0); fnclex",
    // FCOMI/FCOMIP/FUCOMI on the operands themselves
    "fldl 8(%rsi); fldl (%rsi); fcomi %st(1),%st; seta @1; setb @1; sete @1; setp @1; \
     fucomi %st(1),%st; setb @1; fcomip %st(1),%st; sete @1; fnstsw @2; fstp %st(0); fnclex",
    // the constants, rounded by RC
    "fldpi; fstpt @10; fldl2t; fstpt @10; fldl2e; fstpt @10; fldlg2; fstpt @10; fldln2; fstpt @10; \
     fldl2t; fstpl @8; fnstsw @2; fnclex",
    // FILD m64 beyond 2^53: narrowing store, arithmetic, FISTP back
    "fildll 24(%rsi); fsts @4; fnstsw @2; fld %st(0); fistpll @8; faddl 8(%rsi); fstpt @10; fnstsw @2; fnclex",
    // integer stores and FRNDINT of plain doubles
    "fldl (%rsi); fistl @4; fnstsw @2; frndint; fistpll @8; fnstsw @2; fnclex",
    // VarCyFromR8's sequence
    "fldl (%rsi); fmull 32(%rsi); fistpll @8; fnstsw @2; fnclex",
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
            let len = n.to_string().len();
            s.push_str(&format!("{at}(%rdi)"));
            at += n;
            rest = &rest[k + 1 + len..];
        }
        s.push_str(rest);
        out.push_str(&s);
        out.push_str("; ");
    }
    assert!(at <= SLOT, "results {at} bytes");
    out.push_str("add $40,%rsi; add $512,%rdi; dec %ecx; jnz 1b; xor %eax,%eax");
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

/// A double: mostly normal with exponents within +-`max_exp`, special values now and then
/// (`special`), integers, and values whose quotients and products land on halfway cases.
fn value(rng: &mut Rng, max_exp: u64, special: bool) -> f64 {
    let sign = if rng.below(2) == 0 { 1.0 } else { -1.0 };
    let k = rng.below(if special { 16 } else { 12 });
    let v = match k {
        0 => rng.below(1 << 20) as f64 + 1.0,
        1 => (rng.u64() >> 11) as f64,
        2 => 1.0 + (rng.below(1 << 24) as f64) / (1u64 << 24) as f64,
        3 => 3.0 * 2f64.powi(rng.below(20) as i32 - 10),
        12 => 0.0,
        13 => f64::INFINITY,
        14 => f64::from_bits(0x7ff8_0000_0000_0000 | rng.below(1 << 40)),
        15 => f64::from_bits(1 + rng.below(1 << 51)),
        _ => {
            let m = max_exp.min(1022);
            let e = 1023 + rng.below(2 * m + 1) - m;
            f64::from_bits(rng.u64() & ((1 << 52) - 1) | e << 52)
        }
    };
    sign * v
}

fn input(rng: &mut Rng, cw: u16, max_exp: u64, special: bool) -> Vec<u8> {
    let mut data = vec![0u8; OUT + SLOT * SETS + 0x1000];
    data[0..2].copy_from_slice(&cw.to_le_bytes());
    for k in 0..SETS {
        let o = OPS + 40 * k;
        let a = if k == 0 {
            // VarCyFromR8's case (vartype.c:3264): 0xbfffffff_ffffff23 at 64 bits
            -"461168601842738.7904".parse::<f64>().unwrap()
        } else {
            value(rng, max_exp, special)
        };
        let b = if rng.below(4) == 0 {
            // near a: cancellation, quotients near 1
            a * (1.0 + (rng.below(1 << 10) as f64 - 512.0) * 2f64.powi(-40))
        } else {
            value(rng, max_exp, special)
        };
        data[o..o + 8].copy_from_slice(&a.to_le_bytes());
        data[o + 8..o + 16].copy_from_slice(&b.to_le_bytes());
        let (fa, fb) = (
            value(rng, max_exp.min(60), special) as f32,
            value(rng, max_exp.min(60), special) as f32,
        );
        data[o + 16..o + 20].copy_from_slice(&fa.to_le_bytes());
        data[o + 20..o + 24].copy_from_slice(&fb.to_le_bytes());
        let i: i64 = match rng.below(4) {
            0 => rng.below(1 << 50) as i64,
            1 => i64::MIN,
            _ => rng.u64() as i64,
        };
        data[o + 24..o + 32].copy_from_slice(&i.to_le_bytes());
        data[o + 32..o + 40].copy_from_slice(&10000.0f64.to_le_bytes());
    }
    data
}

fn snap() -> Snap {
    let w = testkit::window();
    let mut s = Snap::default();
    s.gpr[reg::RBX] = w.data;
    s.gpr[reg::RSP] = w.data + (OUT + SLOT * SETS + 0xf00) as u64;
    s.rflags = 0x202;
    s.mxcsr = 0x1f80;
    s
}

/// The first differing byte, for the report.
fn locate(want: &[u8], got: &[u8]) -> String {
    match (OUT..OUT + SLOT * SETS).find(|&k| want[k] != got[k]) {
        Some(k) => format!(" (set {}, byte {})", (k - OUT) / SLOT, (k - OUT) % SLOT),
        None => String::new(),
    }
}

/// MXCSR's flags in a JIT run: the x87 fast paths may add the host flags of their arithmetic
/// (a known deviation, x86-emulator.md 10.19), accepted as a superset.
fn mxcsr_superset(want: &Snap, got: &mut Snap) {
    if got.mxcsr & want.mxcsr & 0x3f == want.mxcsr & 0x3f {
        got.mxcsr = (got.mxcsr & !0x3f) | (want.mxcsr & 0x3f);
    }
}

#[test]
fn exact_x87_matches_rosetta() {
    let _g = testkit::lock();
    let Some(mut oracle) = GoldenOracle::start("x87_exact") else {
        eprintln!("SKIP: x86 oracle not available");
        return;
    };
    let code = code();
    let snap = snap();
    let mut failures = Vec::new();
    for pc in [0u16, 2, 3] {
        for rc in 0..4u16 {
            let cw = 0x007f | pc << 8 | rc << 10;
            for seed in 1..=4u64 {
                let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (cw as u64) << 8);
                let data = input(&mut rng, cw, if seed == 4 { 1100 } else { 60 }, seed >= 3);
                let case = Case {
                    name: "exact",
                    code: &code,
                    data: &data,
                    snap,
                    flag_mask: fl::ARITH,
                };
                let want = oracle.run(&code, &data, &snap).expect("oracle");
                for (mname, mode) in [("interp", Mode::Interp), ("jit", Mode::Jit)] {
                    let mut got =
                        testkit::run_emulated(&case, mode, Config::default()).expect("run");
                    if mode == Mode::Jit {
                        mxcsr_superset(&want.0, &mut got.0);
                    }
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

#[test]
fn exact_x87_jit_matches_interpreter() {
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
    let mut cws = Vec::new();
    for pc in [0u16, 1, 2, 3] {
        for rc in 0..4u16 {
            cws.push(0x007f | pc << 8 | rc << 10);
        }
    }
    // unmasked PE, IE, ZE, OE, UE, DE (each alone, under a directed RC and 24/53 bits too)
    cws.extend([
        0x025fu16, 0x0e5f, 0x005f, 0x027e, 0x067e, 0x027b, 0x0277, 0x0a77, 0x026f, 0x007d, 0x1332,
    ]);
    for cw in cws {
        for seed in 1..=12u64 {
            let mut rng = Rng(seed.wrapping_mul(0x2545_f491_4f6c_dd1d) ^ (cw as u64) << 20);
            let max_exp = [60, 300, 1023, 1100][seed as usize % 4];
            let data = input(&mut rng, cw, max_exp, seed % 3 != 0);
            let case = Case {
                name: "exact",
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
                let mut got = testkit::run_emulated(&case, Mode::Jit, cfg).expect("jit");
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

fn x87_helpers() -> u64 {
    helper_profile()
        .iter()
        .filter(|e| e.0.starts_with("X87("))
        .map(|e| e.1)
        .sum()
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

/// One pass over a row at RSI: floats a, b, c and d at 0, a 32-bit integer at 16, a 64-bit one at
/// 24; each `@` is the next 8-byte result slot at RDI.
const DIRECTED: &str = "flds (%rsi); fmuls 4(%rsi); fadds 8(%rsi); fsts @; fnstsw @; \
    fsubs 12(%rsi); fdivs (%rsi); fstpl @; fnstsw @; fnclex; \
    flds 4(%rsi); fsubrs 8(%rsi); fstl @; fnstsw @; fdivrs 12(%rsi); fstps @; fnstsw @; fnclex; \
    fildl 16(%rsi); fld %st(0); fmuls (%rsi); fxch; fchs; fadds 4(%rsi); fstpl @; fstps @; \
    fnstsw @; fnclex; \
    fildll 24(%rsi); fsts @; fnstsw @; fld %st(0); fdivs 8(%rsi); fxch; fstpl @; fchs; fstpl @; \
    fnstsw @; fnclex; \
    flds 12(%rsi); fadds (%rsi); fildl 16(%rsi); fcom %st(1); fnstsw @; fcoms 4(%rsi); fnstsw @; \
    fcomi %st(1), %st; seta @; sete @; fxch; fucomi %st(1), %st; setb @; fcomip %st(1), %st; \
    setae @; fstp %st(0); fnclex";

/// The four operations, integer loads, stores and compares under every rounding mode at 24-bit and
/// 53-bit precision: the interpreter's results without its helper.
#[test]
fn directed_rounding_needs_no_helper() {
    const ROWS: usize = 128;
    let (pass, out) = slots(DIRECTED);
    let src = format!(
        "fninit; fldcw (%rbx); mov ${ROWS}, %ecx; lea 0x1000(%rbx), %rsi; lea 0x3000(%rbx), %rdi; \
         1: {pass}; add $32, %rsi; add ${out}, %rdi; dec %ecx; jnz 1b; xor %eax, %eax"
    );
    let _g = testkit::lock();
    let code = testkit::assemble(&format!("_f:\n{}\n_zz_end:\n", src.replace("; ", "\n")))
        .expect("assemble")
        .func("f")
        .to_vec();
    HELPER_PROFILE.store(true, Ordering::SeqCst);
    for pc in [0u16, 2] {
        for rc in 0..4u16 {
            let cw = 0x7f | pc << 8 | rc << 10;
            let mut rng = Rng(0x0d12_ec7e_d000 | cw as u64);
            let mut data = vec![0u8; 0x3000 + ROWS * out];
            data[..2].copy_from_slice(&cw.to_le_bytes());
            for k in 0..ROWS {
                let row = &mut data[0x1000 + 32 * k..][..32];
                for n in 0..4 {
                    let exp = 127 - 20 + rng.below(41) as u32;
                    let v = rng.u64() as u32 & !(0xff << 23) | exp << 23;
                    row[4 * n..][..4].copy_from_slice(&v.to_le_bytes());
                }
                // (mostly more bits than a float holds, never more than a double does)
                let int = (rng.u64() as i32 >> rng.below(6)) | 1;
                let long = (rng.u64() as i64 >> (11 + rng.below(20))) | 1;
                row[16..20].copy_from_slice(&int.to_le_bytes());
                row[24..32].copy_from_slice(&long.to_le_bytes());
            }
            let mut snap = snap();
            snap.gpr[reg::RSP] = snap.gpr[reg::RBX] + 0xf00;
            let case = Case {
                name: "directed",
                code: &code,
                data: &data,
                snap,
                flag_mask: fl::ARITH,
            };
            let want = testkit::run_emulated(&case, Mode::Interp, Config::default()).expect("i");
            let before = x87_helpers();
            let mut got = testkit::run_emulated(&case, Mode::Jit, Config::default()).expect("jit");
            assert_eq!(x87_helpers(), before, "cw {cw:#x}: {:?}", helper_profile());
            mxcsr_superset(&want.0, &mut got.0);
            let d = testkit::diff(&want, &got, fl::ARITH);
            assert!(d.is_empty(), "cw {cw:#x}:\n{d}");
        }
    }
}

/// Under 64-bit precision (the default of some compilers' runtimes) the fast paths keep the results the
/// doubles hold exactly: integer arithmetic through the FPU makes no helper call.
#[test]
fn exact_results_under_64_bit_precision_skip_the_helper() {
    let _g = testkit::lock();
    let code = testkit::assemble(
        ".globl _f\n_f:\nfninit\nfldcw (%rbx)\nmov $64,%ecx\nlea 0x1000(%rbx),%rsi\n1:\n\
         fildl (%rsi)\nfiaddl 4(%rsi)\nfildl 4(%rsi)\nfmul %st(1),%st\nfsubl 8(%rsi)\n\
         fmuls 16(%rsi)\nfaddp\nfistpll 24(%rsi)\nadd $32,%rsi\ndec %ecx\njnz 1b\n\
         xor %eax,%eax\n.globl _zz_end\n_zz_end:\n",
    )
    .expect("assemble")
    .func("f")
    .to_vec();
    HELPER_PROFILE.store(true, Ordering::SeqCst);
    for cw in [0x037fu16, 0x1332] {
        let mut rng = Rng(0x7063_3634 ^ cw as u64);
        let mut data = vec![0u8; 0x5000];
        data[0..2].copy_from_slice(&cw.to_le_bytes());
        for k in 0..64 {
            let o = 0x1000 + 32 * k;
            let a = rng.below(1 << 16) as i32 - (1 << 15);
            let b = rng.below(1 << 16) as i32 - (1 << 15);
            data[o..o + 4].copy_from_slice(&a.to_le_bytes());
            data[o + 4..o + 8].copy_from_slice(&b.to_le_bytes());
            data[o + 8..o + 16].copy_from_slice(&(rng.below(1000) as f64).to_le_bytes());
            data[o + 16..o + 20].copy_from_slice(&4.0f32.to_le_bytes());
        }
        let case = Case {
            name: "pc64",
            code: &code,
            data: &data,
            snap: snap(),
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
        mxcsr_superset(&want.0, &mut got.0);
        let d = testkit::diff(&want, &got, fl::ARITH);
        assert!(d.is_empty(), "cw {cw:#x}:\n{d}");
    }
}

/// oleaut32's VarCyFromR8 on i386 (vartype.c): control word 0x137f (64-bit precision), FLD
/// m64, FMUL m64 by 10000, FISTP m64. Windows gives 0xbfffffff_ffffff23 for
/// -461168601842738.7904 (vartype tests 3264/3363); double precision gave another integer.
#[test]
fn varcy_from_r8_rounds_at_64_bits() {
    let _g = testkit::lock();
    let code = testkit::assemble(
        ".globl _f\n_f:\nfnclex\nfldcw (%rbx)\nfldl 8(%rbx)\nfmull 16(%rbx)\nfistpll 24(%rbx)\n\
         fnstsw 32(%rbx)\nxor %eax,%eax\n.globl _zz_end\n_zz_end:\n",
    )
    .expect("assemble")
    .func("f")
    .to_vec();
    let mut data = vec![0u8; 0x1000];
    data[0..2].copy_from_slice(&0x137fu16.to_le_bytes());
    data[8..16].copy_from_slice(&(-"461168601842738.7904".parse::<f64>().unwrap()).to_le_bytes());
    data[16..24].copy_from_slice(&10000.0f64.to_le_bytes());
    let case = Case {
        name: "varcy",
        code: &code,
        data: &data,
        snap: snap(),
        flag_mask: fl::ARITH,
    };
    for (name, mode) in [("interp", Mode::Interp), ("jit", Mode::Jit)] {
        let (_, out) = testkit::run_emulated(&case, mode, Config::default()).expect("run");
        let v = u64::from_le_bytes(out[24..32].try_into().unwrap());
        assert_eq!(v, 0xbfff_ffff_ffff_ff23, "{name}");
        // no overflow or invalid (the function's check), PE
        let sw = u16::from_le_bytes([out[32], out[33]]);
        assert_eq!(sw & 0x9, 0, "{name} status {sw:#x}");
    }
}

/// With Config::fp_exceptions on (the default) the unmasked control words of
/// [`exact_x87_jit_matches_interpreter`] deliver #MF where the interpreter does, at the same
/// instruction with the same state; where nothing is raised the runs end alike.
#[test]
fn exceptions_match_with_the_switch_on() {
    if std::env::var("VMMATE_X86_LEVERS_FORCE").is_ok_and(|v| v.contains("fp_exceptions_off")) {
        eprintln!("SKIPPED: the switch is forced off");
        return;
    }
    let _g = testkit::lock();
    let code = code();
    let snap = snap();
    let mut failures = Vec::new();
    let mut faults = 0;
    for cw in [
        0x025fu16, 0x0e5f, 0x005f, 0x027e, 0x067e, 0x027b, 0x0277, 0x0a77, 0x026f, 0x007d, 0x1332,
    ] {
        for seed in 1..=12u64 {
            let mut rng = Rng(seed.wrapping_mul(0x2545_f491_4f6c_dd1d) ^ (cw as u64) << 20);
            let max_exp = [60, 300, 1023, 1100][seed as usize % 4];
            let data = input(&mut rng, cw, max_exp, seed % 3 != 0);
            let case = Case {
                name: "exact-on",
                code: &code,
                data: &data,
                snap,
                flag_mask: fl::ARITH,
            };
            let want = testkit::run_emulated(&case, Mode::Interp, Config::default());
            let wst = testkit::last_state();
            let got = testkit::run_emulated(&case, Mode::Jit, Config::default());
            let gst = testkit::last_state();
            match (want, got) {
                (Ok(w), Ok(mut g)) => {
                    mxcsr_superset(&w.0, &mut g.0);
                    let d = testkit::diff(&w, &g, fl::ARITH);
                    if !d.is_empty() {
                        failures.push(format!("cw {cw:#x} seed {seed}:\n{d}"));
                    }
                }
                (Err(w), Err(g)) => {
                    faults += 1;
                    let key = |c: &vmmate_x86::CpuState| {
                        (c.rip, c.gpr, c.x87_cw_sw, c.x87_fip, c.x87_fdp, c.x87_fop)
                    };
                    if w != g || key(&wst) != key(&gst) {
                        failures.push(format!(
                            "cw {cw:#x} seed {seed}: {w:?} at {:#x} / {g:?} at {:#x}, cw_sw {:#x} / {:#x}\n",
                            wst.rip, gst.rip, wst.x87_cw_sw, gst.x87_cw_sw
                        ));
                    }
                }
                (w, g) => failures.push(format!(
                    "cw {cw:#x} seed {seed}: interpreter {:?}, jit {:?}\n",
                    w.err(),
                    g.err()
                )),
            }
        }
    }
    assert!(faults > 0, "no #MF delivered");
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures[..failures.len().min(6)].join("")
    );
}
