//! X87-FAST (docs/designs/x86-x87-fast.md): x87 double runs under 64-bit precision
//! control, `Config::x87_pc64` (`VMMATE_X86_X87_PC64`), must leave exactly what the per-op code
//! and the interpreter leave (the stack with empty registers' values and kept 80-bit values,
//! tags, TOP, the status word, memory, MXCSR, the state at a fault), under every rounding
//! control and exception mask, PC 64 and the reserved 01, with SW.PE and MXCSR flags preset or
//! not. Bodies: common x87 forms (m32 cross products, a * -s + c, compares read by
//! FNSTSW, runs next to FSIN/FCOS/FPREM) and others. And `Config::x87_reduced`
//! (`VMMATE_X86_X87_REDUCED`): PC 64 computed as PC 53, not exact by design.

use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::{self, Config, fault};
use vmmate_x86::testkit::{self, Case, Rng, Snap};
use vmmate_x86::{Fault, Mode};

/// Run bodies; `B` is the data base register. Data: 16 floats at 0, 16 doubles at 0x40, four
/// i32 at 0xc0, 3.0 at 0xe0, control words at 0x3f0 (the case's), 0x3f2 (0x37f), 0x3f4
/// (0x27f), outputs at 0x200.
const BODIES: &[&str] = &[
    // registers read first (a MOV ends the loads' run): products of them, a compare read by
    // FNSTSW, C1 of the last store read
    "flds 0(B); flds 4(B); flds 8(B); mov %eax, %ecx; fld %st(2); fmuls 12(B); fld %st(2); \
     fmuls 16(B); fsubrp; fcoms 20(B); fnstsw %ax; fstps 0x200(B); fnstsw %ax; fstp %st(0); \
     fstp %st(0); fstp %st(0)",
    // a product consumed by a sum (the bet on a float register), the last compare of tracked
    // values, FUCOMPP
    "flds 0(B); flds 4(B); mov %eax, %ecx; fld %st(1); fmul %st(1), %st; fadds 8(B); \
     fld %st(1); fmuls 12(B); fucompp; fnstsw %ax; fstp %st(0); fstp %st(0)",
    // doubles: products of 53-bit registers, sums left on the stack (their 64-bit values kept)
    "fldl 0x40(B); fldl 0x48(B); mov %eax, %ecx; fld %st(1); fmul %st(1), %st; faddl 0x50(B); \
     fld %st(1); fmull 0x58(B); fsubrp; mov %eax, %ecx; fstpl 0x200(B); fstpl 0x208(B); \
     fstpl 0x210(B)",
    // per-op instructions next to runs: FSIN, FCOS, FPREM, FNSTSW
    "flds 0(B); fsin; flds 4(B); fmuls 8(B); fadd %st(1), %st; flds 12(B); fmuls 16(B); \
     fsubrp; fcos; fstps 0x200(B); fldl 0xe0(B); fxch; fprem; fnstsw %ax; fstps 0x204(B); \
     fstp %st(0)",
    // a dot product (a sum consumed by a sum: no 64-bit variant)
    "flds 0(B); fmuls 4(B); flds 8(B); fmuls 12(B); faddp; flds 16(B); fmuls 20(B); faddp; \
     fstps 0x200(B)",
    // integers and constants
    "fildl 0xc0(B); fld1; fadd %st(1), %st; fimull 0xc4(B); fldz; fadd %st(1), %st; \
     fstps 0x200(B); fstp %st(0); fstp %st(0)",
];

/// Prefixes: none; SW.PE set by an inexact division at 53-bit precision; two kept 80-bit values
/// (1/3 at 64-bit precision) on the stack.
const PREFIXES: &[&str] = &[
    "",
    "fldcw 0x3f4(B); fld1; fdivl 0xe0(B); fstp %st(0); fldcw 0x3f0(B); ",
    "fldcw 0x3f2(B); fld1; fdivl 0xe0(B); fld1; fdivl 0xe0(B); fldcw 0x3f0(B); ",
];

fn asm(body: &str, bits32: bool) -> Vec<u8> {
    let b = if bits32 { "%ebx" } else { "%rbx" };
    let src = format!(
        "{}_p:\n{}\n_e:\n",
        if bits32 { ".code32\n" } else { "" },
        body.replace("(B)", &format!("({b})")).replace("; ", "\n")
    );
    testkit::assemble(&src)
        .expect("assemble")
        .func("p")
        .to_vec()
}

fn window(bits32: bool) -> testkit::Window {
    if bits32 {
        testkit::window32()
    } else {
        testkit::window()
    }
}

struct Out {
    r: Result<(Snap, Vec<u8>), Fault>,
    x87: String,
    cw_sw: u32,
    rip: u64,
}

fn run(bits32: bool, code: &[u8], data: &[u8], mxcsr: u64, mode: Mode, cfg: Config) -> Out {
    let w = window(bits32);
    let mut s = Snap {
        rflags: 0x202,
        mxcsr,
        ..Snap::default()
    };
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    let case = Case {
        name: "x87_fast",
        code,
        data,
        snap: s,
        flag_mask: 0,
    };
    let r = if bits32 {
        testkit::run_emulated32(&case, mode, cfg)
    } else {
        testkit::run_emulated(&case, mode, cfg)
    };
    let mut c = testkit::last_state();
    // (an exact copy whose mask bits are clear is never read)
    for k in 0..8 {
        if c.x87.exact_mask & (0x101 << k) == 0 {
            c.x87.exact_m[k] = 0;
            c.x87.exact_se[k] = 0;
        }
    }
    Out {
        r,
        x87: format!("{:?}", c.x87),
        cw_sw: c.x87_cw_sw,
        rip: c.rip,
    }
}

/// The same state; MXCSR exactly when `exact` (per-op against the double runs), else a
/// superset of the interpreter's flags (the x87 fast paths leave the host's PE in MXCSR).
fn agree(what: &str, a: &Out, b: &Out, exact: bool) {
    match (&a.r, &b.r) {
        (Ok(x), Ok(y)) => {
            let mut y = y.clone();
            if !exact && y.0.mxcsr & x.0.mxcsr & 0x3f == x.0.mxcsr & 0x3f {
                y.0.mxcsr = (y.0.mxcsr & !0x3f) | (x.0.mxcsr & 0x3f);
            }
            let d = testkit::diff(x, &y, 0);
            assert!(d.is_empty(), "{what}:\n{d}");
            if exact {
                assert_eq!(x.0.mxcsr, y.0.mxcsr, "{what}: MXCSR");
            }
        }
        (Err(f), Err(g)) => {
            assert_eq!(f, g, "{what}: fault");
            assert_eq!(a.rip, b.rip, "{what}: fault RIP");
        }
        (x, y) => panic!("{what}: {:?} vs {:?}", x.as_ref().err(), y.as_ref().err()),
    }
    assert_eq!((&a.x87, a.cw_sw), (&b.x87, b.cw_sw), "{what}: x87 state");
}

fn pick32(rng: &mut Rng, special: bool) -> f32 {
    let sign = if rng.below(2) == 0 { 1.0 } else { -1.0 };
    if special {
        return match rng.below(14) {
            0 => 0.0,
            1 => -0.0,
            2 => f32::from_bits(rng.below(1 << 23) as u32 + 1),
            3 => sign * f32::MAX,
            4 => sign * f32::MIN_POSITIVE,
            5 => f32::INFINITY,
            6 => f32::NAN,
            7 => sign * 1e30,
            8 => sign * 1e-30,
            9 => sign * 16_777_215.0,
            10 => sign * (1.0 + f32::EPSILON),
            11 => sign * 0.5,
            12 => sign * 1.5,
            _ => sign * 3.0e38,
        };
    }
    let m = 1.0 + (rng.below(1 << 23) as f32) / (1u32 << 23) as f32;
    sign * m * 2f32.powi(rng.below(24) as i32 - 12)
}

fn pick64(rng: &mut Rng, special: bool) -> f64 {
    let sign = if rng.below(2) == 0 { 1.0 } else { -1.0 };
    if special {
        return match rng.below(10) {
            0 => 0.0,
            1 => sign * f64::MAX,
            2 => sign * 1e-300,
            3 => sign * f64::MIN_POSITIVE,
            4 => f64::INFINITY,
            5 => f64::NAN,
            6 => sign * (1.0 + 2f64.powi(-24)),
            7 => sign * 2f64.powi(-60),
            8 => sign * 2f64.powi(-1000),
            _ => sign * 1e-310,
        };
    }
    let m = 1.0 + (rng.below(1 << 52) as f64) / (1u64 << 52) as f64;
    let m = if rng.below(2) == 0 {
        (m as f32) as f64
    } else {
        m
    };
    sign * m * 2f64.powi(rng.below(40) as i32 - 20)
}

fn data(rng: &mut Rng, cw: u16, special: u64) -> Vec<u8> {
    let mut d = vec![0u8; 0x1000];
    let sp = |rng: &mut Rng| special != 0 && rng.below(special) == 0;
    for k in 0..16 {
        let s = sp(rng);
        d[4 * k..4 * k + 4].copy_from_slice(&pick32(rng, s).to_le_bytes());
        let s = sp(rng);
        d[0x40 + 8 * k..0x48 + 8 * k].copy_from_slice(&pick64(rng, s).to_le_bytes());
    }
    for k in 0..4 {
        let v: i32 = match rng.below(3) {
            0 => rng.u64() as i32,
            1 => (rng.u64() % 2001) as i32 - 1000,
            _ => (1 << 24) + 1,
        };
        d[0xc0 + 4 * k..0xc4 + 4 * k].copy_from_slice(&v.to_le_bytes());
    }
    d[0xe0..0xe8].copy_from_slice(&3.0f64.to_le_bytes());
    d[0x3f0..0x3f2].copy_from_slice(&cw.to_le_bytes());
    d[0x3f2..0x3f4].copy_from_slice(&0x37fu16.to_le_bytes());
    d[0x3f4..0x3f6].copy_from_slice(&0x27fu16.to_le_bytes());
    d
}

/// The default and xtajit's x87 levers (the engine's set), each with the double runs.
fn configs() -> Vec<(&'static str, Config)> {
    let t1 = Config::default().with_levers("x87_t1").unwrap();
    [("default", Config::default()), ("x87_t1", t1)]
        .into_iter()
        .map(|(n, c)| (n, Config { x87_f64: true, ..c }))
        .collect()
}

fn engine() -> Config {
    Config {
        x87_f64: true,
        ..Config::default().with_levers("x87_t1").unwrap()
    }
}

/// Interpreter, the per-op JIT (with the double runs at 24/53 bits) and the JIT with the
/// 64-bit variants, from the same state.
fn check(bits32: bool, body: &str, d: &[u8], mxcsr: u64, what: &str) {
    let code = asm(body, bits32);
    let i = run(bits32, &code, d, mxcsr, Mode::Interp, Config::default());
    for (name, cfg) in configs() {
        let off = run(bits32, &code, d, mxcsr, Mode::Jit, cfg);
        let on = run(
            bits32,
            &code,
            d,
            mxcsr,
            Mode::Jit,
            Config {
                x87_pc64: true,
                ..cfg
            },
        );
        agree(
            &format!("{what} [{name}] interpreter vs per-op"),
            &i,
            &off,
            false,
        );
        agree(
            &format!("{what} [{name}] interpreter vs pc64"),
            &i,
            &on,
            false,
        );
        agree(&format!("{what} [{name}] per-op vs pc64"), &off, &on, true);
    }
}

fn differential(bits32: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    // X87_FAST_SAMPLES=n: n per control word (0x37f 6n times); unset: 0x37f eight times and
    // three others drawn per body and prefix
    let samples: Option<u64> = std::env::var("X87_FAST_SAMPLES")
        .ok()
        .and_then(|v| v.parse().ok());
    let all: Vec<u16> = [3u16, 1]
        .into_iter()
        .flat_map(|pc| {
            (0..4u16).flat_map(move |rc| {
                [0x3fu16, 0x1f, 0x3b].map(|mask| 0x40 | mask | pc << 8 | rc << 10)
            })
        })
        .collect();
    let (runs0, ent0, rb0) = (
        jit::X87_PC64_RUNS.load(Relaxed),
        jit::X87_PC64_ENTRIES.load(Relaxed),
        jit::X87_F64_ROLLBACKS.load(Relaxed),
    );
    let mut rng = Rng(0x87fa_5700 + bits32 as u64);
    let mut cases = 0;
    for (b, body) in BODIES.iter().enumerate() {
        for (p, pre) in PREFIXES.iter().enumerate() {
            let src = format!("fldcw 0x3f0(B); {pre}{body}");
            let controls: Vec<(u16, u64)> = match samples {
                Some(n) => all
                    .iter()
                    .map(|&cw| (cw, if cw == 0x37f { 6 * n } else { n }))
                    .collect(),
                None => {
                    let mut v = vec![(0x37f, 8)];
                    for _ in 0..3 {
                        v.push((all[rng.below(all.len() as u64) as usize], 1));
                    }
                    v
                }
            };
            for (cw, n) in controls {
                for s in 0..n {
                    let d = data(&mut rng, cw, if s % 2 == 0 { 0 } else { 4 });
                    let mxcsr = [0x1f80u64, 0x1fa0, 0x1fa0, 0x1fa1][rng.below(4) as usize];
                    check(
                        bits32,
                        &src,
                        &d,
                        mxcsr,
                        &format!("body {b} prefix {p} cw {cw:#x} mxcsr {mxcsr:#x} sample {s}"),
                    );
                    cases += 1;
                }
            }
        }
    }
    let (runs, ent, rb) = (
        jit::X87_PC64_RUNS.load(Relaxed),
        jit::X87_PC64_ENTRIES.load(Relaxed),
        jit::X87_F64_ROLLBACKS.load(Relaxed),
    );
    eprintln!(
        "x87_fast differential bits32 {bits32}: {cases} cases, pc64 runs {} entered {} rollbacks {}",
        runs - runs0,
        ent - ent0,
        rb - rb0
    );
    assert!(runs > runs0, "no 64-bit variant translated");
    if cfg!(debug_assertions) {
        assert!(ent > ent0, "no 64-bit variant entered");
    }
    assert!(rb > rb0, "no rollback taken");
}

#[test]
fn x87_pc64_matches_i386() {
    if testkit::skip_i386() {
        return;
    }
    differential(true);
}

#[test]
fn x87_pc64_matches_x64() {
    differential(false);
}

/// Common float forms with ordinary float data at 0x37f, SW.PE and MXCSR.PE set: their 64-bit
/// variants are entered and none rolls back.
#[test]
fn x87_pc64_common_forms_enter_without_rollback() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let mut rng = Rng(0x4ea7);
    for (b, body) in BODIES.iter().enumerate().take(2) {
        for _ in 0..8 {
            let d = data(&mut rng, 0x37f, 0);
            let src = format!("fldcw 0x3f0(B); {}{body}", PREFIXES[1]);
            let code = asm(&src, false);
            let (ent0, rb0) = (
                jit::X87_PC64_ENTRIES.load(Relaxed),
                jit::X87_F64_ROLLBACKS.load(Relaxed),
            );
            let off = run(false, &code, &d, 0x1fa0, Mode::Jit, engine());
            let on = run(
                false,
                &code,
                &d,
                0x1fa0,
                Mode::Jit,
                Config {
                    x87_pc64: true,
                    ..engine()
                },
            );
            agree(&format!("body {b}"), &off, &on, true);
            assert_eq!(
                jit::X87_F64_ROLLBACKS.load(Relaxed),
                rb0,
                "body {b}: rolled back"
            );
            if cfg!(debug_assertions) {
                assert!(
                    jit::X87_PC64_ENTRIES.load(Relaxed) > ent0,
                    "body {b}: no 64-bit variant entered"
                );
            }
        }
    }
}

/// Values built so that the double result differs from x87's at 64 bits where it shows:
/// 1 + 2^-24 + 2^-60 rounds to the 24-bit midpoint 1 + 2^-24 at 53 bits (RN24 of that is 1,
/// x87's RN24(RN64) is 1 + 2^-23); a sum that is a float while x87's is not (C1); a tiny
/// result; a compare whose operands differ only below the double's precision. Each must roll
/// back to the per-op code and agree with it and the interpreter, x86-64 and i386.
#[test]
fn x87_pc64_uncertain_cases_roll_back() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let sum = "fldl 0x40(B); fldl 0x48(B); mov %eax, %ecx; fld %st(1); fmul %st(1), %st; \
               faddl 0x50(B);";
    let cases: &[(String, [f64; 4])] = &[
        (
            format!("{sum} fstps 0x200(B); fnstsw %ax; fstp %st(0); fstp %st(0)"),
            [1.0 + 2f64.powi(-24), 1.0, 2f64.powi(-60), 0.0],
        ),
        (
            format!("{sum} fstps 0x200(B); fnstsw %ax; fstp %st(0); fstp %st(0)"),
            [1.0, 1.0, 2f64.powi(-62), 0.0],
        ),
        (
            format!("{sum} fstps 0x200(B); fstp %st(0); fstp %st(0)"),
            [2f64.powi(-130), 1.0, 2f64.powi(-185), 0.0],
        ),
        (
            format!("{sum} fcoml 0x58(B); fnstsw %ax; fstp %st(0); fstp %st(0); fstp %st(0)"),
            [1.0, 1.0, 2f64.powi(-60), 1.0],
        ),
    ];
    for &bits32 in testkit::guest_widths() {
        for (k, (body, v)) in cases.iter().enumerate() {
            let mut d = data(&mut Rng(k as u64), 0x37f, 0);
            for (j, x) in v.iter().enumerate() {
                d[0x40 + 8 * j..0x48 + 8 * j].copy_from_slice(&x.to_le_bytes());
            }
            let src = format!("fldcw 0x3f0(B); {}{body}", PREFIXES[1]);
            let code = asm(&src, bits32);
            let i = run(bits32, &code, &d, 0x1fa0, Mode::Interp, Config::default());
            let rb0 = jit::X87_F64_ROLLBACKS.load(Relaxed);
            let off = run(bits32, &code, &d, 0x1fa0, Mode::Jit, engine());
            let on = run(
                bits32,
                &code,
                &d,
                0x1fa0,
                Mode::Jit,
                Config {
                    x87_pc64: true,
                    ..engine()
                },
            );
            agree(
                &format!("uncertain case {k} bits32 {bits32} interpreter"),
                &i,
                &on,
                false,
            );
            agree(
                &format!("uncertain case {k} bits32 {bits32}"),
                &off,
                &on,
                true,
            );
            assert!(
                jit::X87_F64_ROLLBACKS.load(Relaxed) > rb0,
                "uncertain case {k} bits32 {bits32}: no rollback"
            );
        }
    }
}

/// Audit of a double-double PC 64 path, as it applies
/// here, where a residual is an exact TwoSum or FMA term of two doubles and never feeds another
/// operation: (1) a result whose double is a power of two with a residual of the opposite sign
/// (either sign of the double) lies in the binade below; (2) results on, just above and just
/// below a 64-bit midpoint; (3) a product whose residual underflows, a product that overflows the
/// double but not x87, and a sum just above DBL_MAX. Interpreter, per-op JIT and the 64-bit
/// variant must agree under every rounding control, x86-64 and i386.
#[test]
fn x87_pc64_audit_952_edges() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let p = |e: i32| 2f64.powi(e);
    let sum = "fldcw 0x3f0(B); fldl 0x40(B); fldl 0x48(B); mov %eax, %ecx; fld %st(1); \
               fmul %st(1), %st; faddl 0x50(B); mov %eax, %ecx; fnstsw %ax";
    let cases: &[[f64; 3]] = &[
        [-1.0, 1.0, 3.0 * p(-66)],
        [1.0, 1.0, -3.0 * p(-66)],
        [-2.0, 0.5, 3.0 * p(-66)],
        [0.5, -4.0, 5.0 * p(-64)],
        [-(1.0 + 3.0 * p(-33)), 1.0 - 3.0 * p(-33), 0.0],
        [1.0, 1.0, p(-64)],
        [-1.0, 1.0, -p(-64)],
        [1.0, 1.0, p(-64) + p(-110)],
        [1.0, 1.0, p(-64) - p(-110)],
        [-1.0, 1.0, -(p(-64) - p(-110))],
        [3.0, 1.0, 3.0 * p(-64)],
        [(1.0 + p(-52)) * p(-500), (1.0 + p(-52)) * p(-500), 0.0],
        [
            (1.0 + p(-52)) * p(-480),
            -(1.0 + p(-51)) * p(-480),
            p(-1000),
        ],
        [p(1000), (1.0 + p(-52)) * p(30), 0.0],
        [f64::MAX, 1.0, p(969)],
        [-f64::MAX, 1.0, -p(969)],
    ];
    for &bits32 in testkit::guest_widths() {
        for cw in [0x37fu16, 0x77f, 0xb7f, 0xf7f, 0x37e] {
            for (k, v) in cases.iter().enumerate() {
                let mut d = data(&mut Rng(k as u64), cw, 0);
                for (j, x) in v.iter().enumerate() {
                    d[0x40 + 8 * j..0x48 + 8 * j].copy_from_slice(&x.to_le_bytes());
                }
                check(
                    bits32,
                    sum,
                    &d,
                    0x1fa0,
                    &format!("audit case {k} cw {cw:#x} bits32 {bits32}"),
                );
            }
        }
    }
}

/// With the switch off no 64-bit variant is translated.
#[test]
fn x87_pc64_off_translates_none() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let runs0 = jit::X87_PC64_RUNS.load(Relaxed);
    let d = data(&mut Rng(7), 0x37f, 0);
    for body in BODIES {
        let code = asm(&format!("fldcw 0x3f0(B); {body}"), false);
        run(false, &code, &d, 0x1fa0, Mode::Jit, engine());
    }
    assert_eq!(jit::X87_PC64_RUNS.load(Relaxed), runs0);
}

/// `Config::x87_reduced`: at 0x37f the JIT computes what the per-op JIT computes at 0x27f
/// (memory, stack, status word), per op and in double runs.
#[test]
fn x87_reduced_computes_pc64_as_pc53() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let mut rng = Rng(0x2ed);
    for (b, body) in BODIES.iter().enumerate() {
        for f64runs in [false, true] {
            for s in 0..6 {
                let d64 = data(&mut rng, 0x37f, if s % 2 == 0 { 0 } else { 4 });
                let mut d53 = d64.clone();
                d53[0x3f0..0x3f2].copy_from_slice(&0x27fu16.to_le_bytes());
                let code = asm(&format!("fldcw 0x3f0(B); {body}"), false);
                let cfg = Config {
                    x87_f64: f64runs,
                    ..Config::default().with_levers("x87_t1").unwrap()
                };
                let ref53 = run(false, &code, &d53, 0x1fa0, Mode::Jit, cfg);
                let red = run(
                    false,
                    &code,
                    &d64,
                    0x1fa0,
                    Mode::Jit,
                    Config {
                        x87_reduced: true,
                        ..cfg
                    },
                );
                let what = format!("reduced body {b} f64 {f64runs} sample {s}");
                match (&ref53.r, &red.r) {
                    (Ok(x), Ok(y)) => {
                        // (the control word in memory differs by design)
                        let (mut x, mut y) = (x.clone(), y.clone());
                        x.1[0x3f0..0x3f6].fill(0);
                        y.1[0x3f0..0x3f6].fill(0);
                        let d = testkit::diff(&x, &y, 0);
                        assert!(d.is_empty(), "{what}:\n{d}");
                    }
                    (x, y) => assert_eq!(x.is_err(), y.is_err(), "{what}"),
                }
                assert_eq!(ref53.x87, red.x87, "{what}: x87 state");
                assert_eq!(ref53.cw_sw >> 16, red.cw_sw >> 16, "{what}: status word");
            }
        }
    }
}

/// Vector x87 loop kernels at 64-bit precision (x64 form; RBX = data, floats at 0x400..,
/// outputs at 0x800..; SW.PE and MXCSR.PE set first, as in typical float workloads).
#[cfg(target_arch = "aarch64")]
const BENCH: &[(&str, &str, &str)] = &[
    (
        "acc",
        "fldz",
        "flds 0x400(%rbx); fmuls 0x404(%rbx); faddp %st, %st(1)",
    ),
    // a polynomial of degree 3
    (
        "cubic",
        "",
        "flds 0x404(%rbx); fmuls 0x400(%rbx); fadds 0x408(%rbx); fmuls 0x400(%rbx); \
         fadds 0x40c(%rbx); fmuls 0x400(%rbx); fadds 0x410(%rbx); fstps 0x800(%rbx)",
    ),
    // a 2x2 determinant with the matrix on the stack
    (
        "det",
        "",
        "flds 0x420(%rbx); flds 0x424(%rbx); flds 0x428(%rbx); flds 0x42c(%rbx); \
         fmul %st(3), %st; fxch; fmul %st(2), %st; fxch; fsub %st(1), %st; \
         fstps 0x804(%rbx); fstp %st(0); fstp %st(0); fstp %st(0)",
    ),
    // one temperature in two other scales, the offset kept on the stack over all passes
    (
        "scales",
        "flds 0x434(%rbx)",
        "flds 0x430(%rbx); fld %st(0); fmuls 0x438(%rbx); fadd %st(2), %st; \
         fstps 0x808(%rbx); fadds 0x43c(%rbx); fstps 0x80c(%rbx)",
    ),
];

/// X87-FAST microbench (ignored): ns per iteration and the loop block's host words (to its back
/// edge; every variant's code, not what one iteration executes) per guest instruction, for the
/// engine's x87 levers at 0x37f with the switches off, x87_pc64, x87_reduced, and at 0x27f
/// (what PC 53 costs). X87_FAST_ITERS (default 500000), X87_FAST_REPS (default 3),
/// X87_FAST_ARMS (a comma list: those arms in that order).
#[cfg(target_arch = "aarch64")]
#[test]
#[ignore = "a benchmark (X87-FAST)"]
fn x87_fast_bench() {
    use std::time::Instant;
    use vmmate_x86::jit::SharedJit;
    use vmmate_x86::{CpuState, Emulator, Exit};
    fault::install_guest_faults();
    let _g = testkit::lock();
    let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
    let iters: u64 = env("X87_FAST_ITERS", "500000")
        .parse()
        .expect("X87_FAST_ITERS");
    let reps: usize = env("X87_FAST_REPS", "3").parse().expect("X87_FAST_REPS");
    let map = || {
        // SAFETY: a fresh anonymous mapping.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                0x10000,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        p as u64
    };
    let data = map();
    // (MXCSR 0x1fbd: IE, ZE, OE, UE and PE set, as games often run)
    let arms: [(&str, u16, u64, Config); 9] = [
        ("off", 0x37f, 0x1fa0, engine()),
        (
            "kept",
            0x37f,
            0x1fa0,
            Config {
                x87_kept: true,
                ..engine()
            },
        ),
        (
            "pc64",
            0x37f,
            0x1fa0,
            Config {
                x87_pc64: true,
                ..engine()
            },
        ),
        (
            "reduced",
            0x37f,
            0x1fa0,
            Config {
                x87_reduced: true,
                ..engine()
            },
        ),
        ("pc53", 0x27f, 0x1fa0, engine()),
        ("pc53ie", 0x27f, 0x1fbd, engine()),
        // (defaults: X87_F64 off, the screened runs and the other x87 levers on)
        (
            "nof64ie",
            0x27f,
            0x1fbd,
            Config {
                x87_f64: false,
                ..engine()
            },
        ),
        (
            "range",
            0x27f,
            0x1fa0,
            Config {
                x87_range: true,
                ..engine()
            },
        ),
        (
            "rangeie",
            0x27f,
            0x1fbd,
            Config {
                x87_range: true,
                ..engine()
            },
        ),
    ];
    for &(name, pre, body) in BENCH {
        let mut s = String::from(
            ".globl _p\n_p:\nfninit\nfldcw 0x3f0(%rbx)\nfld1\nfdivs 0x3e0(%rbx)\nfstp %st(0)\n",
        );
        if !pre.is_empty() {
            s += &format!("{pre}\n");
        }
        s += ".globl _l\n_l:\n";
        s += &body.replace("; ", "\n");
        s += "\ndec %rcx\njnz _l\nfninit\nxor %eax,%eax\n.globl _e\n_e:\n";
        let obj = testkit::assemble(&s).expect("assemble");
        let (p, l, e) = (obj.sym("p"), obj.sym("l"), obj.sym("e"));
        let bytes = obj.text[p..e].to_vec();
        let code = map();
        // SAFETY: the fresh mapping.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), code as *mut u8, bytes.len()) };
        let lp = code + (l - p) as u64;
        let guest = body.split("; ").count() + 2;
        let mut line = format!("x87_fast {name:<6} ({guest:2} insts)");
        let mut outs = Vec::new();
        // X87_FAST_ARMS=a,b,...: these arms in this order (drift checks)
        let pick: Vec<(&str, u16, u64, Config)> = match std::env::var("X87_FAST_ARMS") {
            Ok(v) => v
                .split(',')
                .filter_map(|n| arms.iter().find(|a| a.0 == n).copied())
                .collect(),
            Err(_) => arms.to_vec(),
        };
        for &(arm, cw, mxcsr, cfg) in &pick {
            let once = |n: u64| {
                for k in 0..0x100 / 4 {
                    let v = 1.0f32 + ((k * 7 + k / 8) % 61) as f32 / 64.0 + 1.0 / 3.0;
                    // SAFETY: inside the data mapping.
                    unsafe { ((data + 0x400 + 4 * k) as *mut u32).write(v.to_bits()) };
                }
                // SAFETY: inside the data mapping.
                unsafe {
                    ((data + 0x3e0) as *mut u32).write(3.0f32.to_bits());
                    ((data + 0x3f0) as *mut u16).write(cw);
                }
                let shared = SharedJit::new(cfg);
                let mut emu = Emulator::with_shared(shared.clone());
                emu.add_exit(code + bytes.len() as u64);
                let mut cpu = CpuState::new();
                cpu.rip = code;
                cpu.gpr[1] = n;
                cpu.gpr[3] = data;
                cpu.gpr[4] = data + 0xc000;
                cpu.gpr[6] = data + 0x400;
                cpu.gpr[7] = data + 0x480;
                cpu.mxcsr = mxcsr as u32;
                let t = Instant::now();
                // SAFETY: the code touches the data mapping alone.
                let x = unsafe { emu.run(&mut cpu) };
                let dt = t.elapsed().as_secs_f64();
                assert!(matches!(x, Exit::Boundary(_)), "{x:?}");
                drop(emu);
                let g = shared.lock();
                let words = jit::test_block_code(&g)
                    .into_iter()
                    .find(|b| b.0 == lp)
                    .map(|b| b.2.len())
                    .unwrap_or(0);
                // SAFETY: inside the data mapping.
                let out =
                    unsafe { std::slice::from_raw_parts((data + 0x800) as *const u8, 16).to_vec() };
                (dt, words, out)
            };
            let (rb0, ent0) = (
                jit::X87_F64_ROLLBACKS.load(Relaxed),
                jit::X87_PC64_ENTRIES.load(Relaxed),
            );
            let mut best = f64::MAX;
            let mut words = 0;
            for _ in 0..reps {
                let (t1, w, _) = once(iters);
                let (t2, _, o) = once(2 * iters);
                best = best.min((t2 - t1) / iters as f64 * 1e9);
                words = w;
                if matches!(arm, "off" | "kept" | "pc64") {
                    outs.push(o);
                }
            }
            let (rb, ent) = (
                jit::X87_F64_ROLLBACKS.load(Relaxed) - rb0,
                jit::X87_PC64_ENTRIES.load(Relaxed) - ent0,
            );
            line += &format!(
                "\n    {arm:<10} {best:8.2} ns/iter {words:6} words ({:6.1} w/inst, rollbacks {rb}, pc64 entries {ent})",
                words as f64 / guest as f64
            );
        }
        assert!(
            outs.iter().all(|o| *o == outs[0]),
            "{name}: pc64 output differs from off"
        );
        eprintln!("{line}");
    }
}

/// Arithmetic on kept 80-bit values (`Config::x87_kept`): 1/3 at 64-bit precision, inexact
/// products and sums, chains, FSUBR/FIADD, far exponents, cancellation (0x100: 1/3 as a double,
/// 0x108 as a float).
const KEPT: &[&str] = &[
    "fld1; fdivl 0xe0(B); fld1; fdivl 0xe0(B); fmul %st(1), %st; fadd %st(1), %st; \
     fsubr %st(1), %st; fmulp; fiaddl 0xc0(B); fsubl 0x40(B); fstpl 0x200(B); fnstsw %ax",
    "fldl 0x40(B); fmull 0x48(B); fldl 0x50(B); fmull 0x58(B); faddp; fmuls 0(B); \
     fsubs 4(B); fsubrl 0x60(B); fmul %st(0), %st; fstpl 0x200(B)",
    "fldz; flds 0(B); fmuls 4(B); faddp; fldl 0x48(B); fdivl 0xe0(B); faddp; flds 8(B); \
     fmuls 12(B); faddp; flds 16(B); fmuls 20(B); faddp; fsts 0x200(B); fstpl 0x208(B)",
    "fld1; fdivl 0xe0(B); fmull 0x68(B); faddl 0x40(B); fld1; fdivl 0xe0(B); faddl 0x70(B); \
     fsubrp; fstpl 0x200(B)",
    "fld1; fdivl 0xe0(B); fld %st(0); fsubl 0x100(B); fstpl 0x200(B); fsubs 0x108(B); \
     fstpl 0x208(B); fld1; fdivl 0xe0(B); fld %st(0); fsubp; fstpl 0x210(B)",
    "fld1; fdivl 0xe0(B); fmull 0x40(B); fmul %st(0), %st; fmull 0x48(B); fadd %st(0), %st; \
     fsubl 0x50(B); fstpl 0x200(B); fnstsw %ax",
    // FDIV/FDIVR/FSQRT of doubles and floats at 64-bit precision
    "fldl 0x40(B); fdivl 0x48(B); fstpl 0x200(B); fldl 0x50(B); fabs; fsqrt; fstpl 0x208(B); \
     flds 0(B); fdivrs 4(B); fabs; fsqrt; fnstsw %ax; fstps 0x210(B); fldl 0x58(B); fld1; \
     fdivp; fstpl 0x218(B); flds 8(B); fidivl 0xc0(B); fstpl 0x220(B); fnstsw %ax",
];

fn kept_data(rng: &mut Rng, cw: u16, special: u64) -> Vec<u8> {
    let mut d = data(rng, cw, special);
    d[0x100..0x108].copy_from_slice(&(1.0f64 / 3.0).to_le_bytes());
    d[0x108..0x10c].copy_from_slice(&(1.0f32 / 3.0).to_le_bytes());
    d
}

fn x87_helpers() -> u64 {
    jit::helper_profile()
        .iter()
        .filter(|e| e.0.starts_with("X87("))
        .map(|e| e.1)
        .sum()
}

/// `Config::x87_kept` leaves what the helper leaves (interpreter and the JIT without it), under
/// every precision, rounding control and exception mask; at 0x37f with SW.PE set it takes the
/// helper less often.
#[test]
fn x87_kept_matches() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    jit::HELPER_PROFILE.store(true, std::sync::atomic::Ordering::SeqCst);
    let samples: u64 = std::env::var("X87_FAST_SAMPLES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2);
    let all: Vec<u16> = [3u16, 2, 0]
        .into_iter()
        .flat_map(|pc| {
            (0..4u16).flat_map(move |rc| {
                [0x3fu16, 0x1f, 0x3b].map(|mask| 0x40 | mask | pc << 8 | rc << 10)
            })
        })
        .collect();
    let mut rng = Rng(0x6b37);
    let (mut h_off, mut h_on, mut cases) = (0, 0, 0);
    for (b, body) in KEPT.iter().enumerate() {
        for (p, pre) in PREFIXES.iter().enumerate() {
            let src = format!("fldcw 0x3f0(B); {pre}{body}");
            let code = asm(&src, false);
            for &cw in &all {
                let n = if cw == 0x37f { 6 * samples } else { samples };
                for s in 0..n {
                    let d = kept_data(&mut rng, cw, if s % 2 == 0 { 0 } else { 4 });
                    let mxcsr = [0x1f80u64, 0x1fa0][rng.below(2) as usize];
                    let what =
                        format!("kept body {b} prefix {p} cw {cw:#x} mxcsr {mxcsr:#x} sample {s}");
                    let i = run(false, &code, &d, mxcsr, Mode::Interp, Config::default());
                    for (name, cfg) in configs() {
                        let h0 = x87_helpers();
                        let off = run(false, &code, &d, mxcsr, Mode::Jit, cfg);
                        let h1 = x87_helpers();
                        let on = run(
                            false,
                            &code,
                            &d,
                            mxcsr,
                            Mode::Jit,
                            Config {
                                x87_kept: true,
                                ..cfg
                            },
                        );
                        let h2 = x87_helpers();
                        if cw == 0x37f && p == 1 {
                            h_off += h1 - h0;
                            h_on += h2 - h1;
                        }
                        agree(
                            &format!("{what} [{name}] interpreter vs kept"),
                            &i,
                            &on,
                            false,
                        );
                        agree(&format!("{what} [{name}] per-op vs kept"), &off, &on, false);
                    }
                    cases += 1;
                }
            }
        }
    }
    eprintln!("x87_kept: {cases} cases, helper calls at 0x37f (SW.PE set) {h_off} -> {h_on}");
    assert!(h_on * 2 < h_off, "x87_kept: helper calls {h_off} -> {h_on}");
}

/// An x87 C runtime's pow chain (FYL2X, FRNDINT, F2XM1, FLD1/FADDP, FSCALE) with
/// `vmmate_x86::x87::X87_TRANS80`: pow(10, 2) is 100 and the others within an ulp of the
/// double result, in the interpreter and the JIT alike, under 53- and 64-bit precision.
#[test]
fn x87_trans80_pow() {
    use std::sync::atomic::Ordering::SeqCst;
    fault::install_guest_faults();
    let _g = testkit::lock();
    let code = asm(
        "fldcw 0x3f0(B); fldl 0x48(B); fldl 0x40(B); fyl2x; fld %st(0); frndint; fxch; \
         fsub %st(1), %st; f2xm1; fld1; faddp; fscale; fstp %st(1); fstpl 0x200(B); \
         fnstsw %ax",
        false,
    );
    let cases = [
        (10.0f64, 2.0f64),
        (10.0, 3.0),
        (2.0, 0.5),
        (1.5, 7.3),
        (7.0, -2.5),
        (0.3, 4.0),
    ];
    let pow = |trans80: bool, mode: Mode, cw: u16, x: f64, y: f64| {
        vmmate_x86::x87::X87_TRANS80.store(trans80, SeqCst);
        let mut d = vec![0u8; 0x1000];
        d[0x40..0x48].copy_from_slice(&x.to_le_bytes());
        d[0x48..0x50].copy_from_slice(&y.to_le_bytes());
        d[0x3f0..0x3f2].copy_from_slice(&cw.to_le_bytes());
        let o = run(false, &code, &d, 0x1f80, mode, engine());
        vmmate_x86::x87::X87_TRANS80.store(false, SeqCst);
        let (_, mem) = o.r.expect("runs");
        f64::from_le_bytes(mem[0x200..0x208].try_into().unwrap())
    };
    for cw in [0x27fu16, 0x37f] {
        for &(x, y) in &cases {
            let want = x.powf(y);
            let off = pow(false, Mode::Interp, cw, x, y);
            let jit_off = pow(false, Mode::Jit, cw, x, y);
            let on = pow(true, Mode::Interp, cw, x, y);
            let jit = pow(true, Mode::Jit, cw, x, y);
            // (the generated code's path, switch off: the same wrong doubles)
            assert_eq!(
                off.to_bits(),
                jit_off.to_bits(),
                "{x}^{y}: JIT without TRANS80"
            );
            eprintln!("x87 pow cw {cw:#x}: {x}^{y} = {want:e}: doubles {off:e}, trans80 {on:e}");
            assert_eq!(on.to_bits(), jit.to_bits(), "{x}^{y}: interpreter vs JIT");
            let ulps = (on.to_bits() as i64 - want.to_bits() as i64).abs();
            assert!(
                ulps <= 1,
                "{x}^{y} at {cw:#x}: {on:e} is {ulps} ulps from {want:e}"
            );
        }
        assert_eq!(pow(true, Mode::Interp, cw, 10.0, 2.0), 100.0);
    }
}

/// `Config::x87_range` (`VMMATE_X86_X87_RANGE`): the double runs certified by an exponent
/// window, against the interpreter (MXCSR a superset: the host's PE, as every fast path) and
/// against the double runs with FPSR's checks (MXCSR exactly).
fn check_range(bits32: bool, body: &str, d: &[u8], mxcsr: u64, what: &str) {
    let code = asm(body, bits32);
    let i = run(bits32, &code, d, mxcsr, Mode::Interp, Config::default());
    let off = run(bits32, &code, d, mxcsr, Mode::Jit, engine());
    let on = run(
        bits32,
        &code,
        d,
        mxcsr,
        Mode::Jit,
        Config {
            x87_range: true,
            ..engine()
        },
    );
    agree(&format!("{what} interpreter vs range"), &i, &on, false);
    agree(&format!("{what} fpsr vs range"), &off, &on, true);
}

/// Data whose floats and doubles are `±m * 2^e` around `e` (`e - 1..=e + 1`, random
/// significands; m32 values past float's range become infinities, zeros and denormals), with a
/// zero, a denormal, an infinity or a NaN now and then.
fn range_data(rng: &mut Rng, cw: u16, e: i32, edges: bool) -> Vec<u8> {
    let mut d = data(rng, cw, 0);
    let pick = |rng: &mut Rng| -> f64 {
        let sign = if rng.below(2) == 0 { 1.0 } else { -1.0 };
        if edges && rng.below(6) == 0 {
            return match rng.below(6) {
                0 => 0.0,
                1 => -0.0,
                2 => sign * 1e-310,
                3 => sign * f64::INFINITY,
                4 => f64::NAN,
                _ => sign * f64::MIN_POSITIVE,
            };
        }
        let m = 1.0 + (rng.below(1 << 52) as f64) / (1u64 << 52) as f64;
        let k = (e + rng.below(3) as i32 - 1).clamp(-1074, 1023);
        sign * m * 2f64.powi(k.max(-1022)) * if k < -1022 { 2f64.powi(k + 1022) } else { 1.0 }
    };
    for k in 0..16 {
        let v = pick(rng) as f32;
        d[4 * k..4 * k + 4].copy_from_slice(&v.to_le_bytes());
        let v = pick(rng);
        d[0x40 + 8 * k..0x48 + 8 * k].copy_from_slice(&v.to_le_bytes());
    }
    d
}

/// Every body at 53 and 24 bits, SW.PE clear or set, MXCSR's flags clear or preset (0x1fbd):
/// random operands, then each body's own window found by bisection on the debug
/// entry counter, and operands one binade either side of both of its bounds, with the
/// zero/denormal/infinity/NaN edges mixed in. x86-64 here; i386 (WoW64) runs where the window
/// below 4 GiB can be mapped, on macOS in the signed runner.
#[test]
fn x87_range_matches() {
    range_matches(false);
}

#[test]
fn x87_range_matches_i386() {
    if testkit::skip_i386() {
        return;
    }
    range_matches(true);
}

fn range_matches(bits32: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let entries = || jit::X87_RANGE_ENTRIES.load(Relaxed);
    let (e0, rb0) = (entries(), jit::X87_F64_ROLLBACKS.load(Relaxed));
    let mut rng = Rng(0x87fa_5e00);
    let mut cases = 0;
    let mut windows = Vec::new();
    for (b, body) in BODIES.iter().enumerate() {
        for (p, pre) in PREFIXES.iter().enumerate().take(2) {
            let src = format!("fldcw 0x3f0(B); {pre}{body}");
            let code = asm(&src, bits32);
            for cw in [0x27fu16, 0x07f] {
                for s in 0..4 {
                    let d = data(&mut rng, cw, if s % 2 == 0 { 0 } else { 4 });
                    let mxcsr = [0x1fa0u64, 0x1fbd, 0x1f80, 0x1fa1][s as usize];
                    check_range(
                        bits32,
                        &src,
                        &d,
                        mxcsr,
                        &format!("body {b} prefix {p} cw {cw:#x} sample {s}"),
                    );
                    cases += 1;
                }
                if !cfg!(debug_assertions) {
                    continue;
                }
                // (operands all of magnitude about 2^e: does a certified variant run through?)
                let enters = |e: i32| {
                    let mut r = Rng(e as u64);
                    let d = range_data(&mut r, cw, e, false);
                    let (n, rb) = (entries(), jit::X87_F64_ROLLBACKS.load(Relaxed));
                    let cfg = Config {
                        x87_range: true,
                        ..engine()
                    };
                    let _ = run(bits32, &code, &d, 0x1fbd, Mode::Jit, cfg);
                    // (entered, and not rolled back by a memory operand outside the window)
                    entries() > n && jit::X87_F64_ROLLBACKS.load(Relaxed) == rb
                };
                if !enters(0) {
                    continue;
                }
                let bound = |sign: i32| {
                    let (mut lo, mut hi) = (0, 1100);
                    while lo < hi {
                        let m = (lo + hi + 1) / 2;
                        if enters(sign * m) {
                            lo = m;
                        } else {
                            hi = m - 1;
                        }
                    }
                    sign * lo
                };
                let (top, bottom) = (bound(1), bound(-1));
                windows.push((b, p, cw, bottom, top));
                for e in [
                    top - 1,
                    top,
                    top + 1,
                    top + 2,
                    bottom - 2,
                    bottom - 1,
                    bottom,
                    bottom + 1,
                ] {
                    for s in 0..2 {
                        let d = range_data(&mut rng, cw, e, s == 1);
                        let mxcsr = if s == 0 { 0x1fbd } else { 0x1fa0 };
                        check_range(
                            bits32,
                            &src,
                            &d,
                            mxcsr,
                            &format!("body {b} prefix {p} cw {cw:#x} e {e} sample {s}"),
                        );
                        cases += 1;
                    }
                }
            }
        }
    }
    let (e1, rb1) = (entries(), jit::X87_F64_ROLLBACKS.load(Relaxed));
    eprintln!(
        "x87_range bits32 {bits32}: {cases} cases, certified entries {}, rollbacks {}, windows (body, prefix, cw, bottom, top) {windows:?}",
        e1 - e0,
        rb1 - rb0
    );
    if cfg!(debug_assertions) {
        assert!(e1 > e0, "no certified variant entered");
        assert!(!windows.is_empty(), "no body certified");
    }
}

/// Two sums of squares, their product and the difference of the sums.
const SQUARES: &str = "flds 0(B); fmul %st(0), %st; flds 4(B); fmul %st(0), %st; faddp; \
                       fldl 0x40(B); fmul %st(0), %st; faddl 0x48(B); fld %st(1); \
                       fmul %st(1), %st; fstpl 0x200(B); fxch; fsub %st(1), %st; \
                       fstpl 0x208(B); fstps 0x210(B)";

/// A run whose operands pass the range check: MXCSR's old flags no longer send it to the per-op
/// code. Without `Config::x87_range` they do.
#[test]
fn x87_range_passes_with_old_flags() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let code = asm(&format!("fldcw 0x3f0(B); {}{SQUARES}", PREFIXES[1]), false);
    let mut rng = Rng(0x5a_0a2e5);
    let counts = || {
        [
            jit::X87_F64_SKIPS.load(Relaxed),
            jit::X87_SCREEN_SKIPS.load(Relaxed),
            jit::X87_SCREEN_ROLLBACKS.load(Relaxed),
            jit::X87_RANGE_ENTRIES.load(Relaxed),
        ]
    };
    for s in 0..8 {
        let d = data(&mut rng, 0x27f, 0);
        // (IE, ZE, OE, UE and PE set; every exception masked)
        let mxcsr = 0x1fbd;
        let i = run(false, &code, &d, mxcsr, Mode::Interp, Config::default());
        for x87_range in [true, false] {
            let c0 = counts();
            let cfg = Config {
                x87_range,
                ..engine()
            };
            let r = run(false, &code, &d, mxcsr, Mode::Jit, cfg);
            let c = counts();
            let what = format!("sample {s} range {x87_range}");
            agree(&what, &i, &r, false);
            if x87_range {
                assert_eq!(c[..3], c0[..3], "{what}: sent to the per-op code");
                assert!(
                    !cfg!(debug_assertions) || c[3] > c0[3],
                    "{what}: not entered"
                );
            } else {
                assert!(c[0] > c0[0], "{what}: the old flags went unseen");
            }
        }
    }
}
