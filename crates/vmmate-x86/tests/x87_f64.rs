//! `Config::x87_f64` (`VMMATE_X86_X87_F64`, docs/designs/x86-x87-f64.md): x87 runs computed in
//! doubles under 24/53-bit precision must leave exactly what the per-op code and the interpreter
//! leave: the stack (empty registers' values included), tags, TOP, the status word (C0-C3, PE,
//! UE, OE, DE, IE), memory, MXCSR (exactly as the per-op code) and the state at a fault. Run
//! bodies (dot products, Horner, sqrt/div, register forms, compares, integers, stores) with
//! operands drawn from normal values and every edge the pass must leave for (zeros, f32/f64
//! denormals, the double and single range ends, infinities, NaNs, wide integers), under every
//! precision and rounding control, masked and unmasked exceptions, SW.PE and MXCSR flags
//! preset or not, a stack deep enough to overflow; i386 (where the window below 4 GiB can be
//! mapped, on macOS in the signed runner) and x64.

use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::{self, Config, fault};
use vmmate_x86::testkit::{self, Case, Rng, Snap};
use vmmate_x86::{Fault, Mode};

/// Run bodies; `B` is the data base register. Data: 16 floats at 0, 16 doubles at 0x40, four
/// i32 at 0xc0, four i16 at 0xd0, 3.0 at 0xe0, the control word at 0x3f0 (0x37f at 0x3f2),
/// outputs at 0x200.
const BODIES: &[&str] = &[
    // a vertex component (D3D9-era transform code), floats
    "flds 0(B); fmuls 4(B); flds 8(B); fmuls 12(B); faddp; flds 16(B); fmuls 20(B); faddp; \
     fadds 24(B); fstps 0x200(B)",
    // Horner, doubles
    "fldl 0x40(B); fmull 0x48(B); faddl 0x50(B); fmull 0x48(B); faddl 0x58(B); fmull 0x48(B); \
     faddl 0x60(B); fstpl 0x200(B)",
    // square roots and divisions
    "fldl 0x40(B); fldl 0x48(B); fdivr %st(1), %st; fsqrt; fmul %st(1), %st; fdivl 0x50(B); \
     fsqrt; fstpl 0x200(B); fstpl 0x208(B)",
    // register forms and compares; FNSTSW reads C0-C3 and C1 after the run
    "fldl 0x40(B); fldl 0x48(B); fld %st(1); fmul %st(1), %st; fxch %st(2); fsubr %st(1), %st; \
     fchs; fabs; fadd %st(2), %st; fcom %st(1); fstp %st(2); fcompl 0x50(B); fnstsw %ax; \
     fstpl 0x200(B); fstpl 0x208(B)",
    // integer operands
    "filds 0xd0(B); fildl 0xc0(B); fmulp; fiaddl 0xc4(B); fidivs 0xd2(B); fimull 0xc8(B); \
     fstps 0x200(B)",
    // the last operation's C1, read
    "fldl 0x40(B); fmull 0x48(B); faddl 0x50(B); fnstsw %ax; fstpl 0x200(B)",
    "flds 0(B); fdivs 4(B); fsubrs 8(B); fsts 0x200(B); fnstsw %ax; fstpl 0x208(B)",
    // registers a run reads first (a MOV ends the loads' run)
    "fldl 0x40(B); fldl 0x48(B); fldl 0x50(B); mov %eax, %ecx; fmul %st(1), %st; \
     faddp %st, %st(2); fdivrp; fsqrt; fsubl 0x58(B); fstpl 0x200(B)",
    // popping forms, FST ST(i), FUCOM, FCOMPP
    "fldl 0x40(B); fldl 0x48(B); fldl 0x50(B); fsubrp %st, %st(2); fdivp %st, %st(1); \
     fst %st(3); fmuls 0(B); fucom %st(3); fldl 0x58(B); fcompp; fnstsw %ax; fstpl 0x200(B)",
    // constants
    "fld1; fldz; faddl 0x40(B); fmul %st(1), %st; fld1; fdivrp; fsubp; fstpl 0x200(B)",
    // stores of single and double after a long run
    "flds 0(B); flds 4(B); fmul %st(1), %st; fadds 8(B); fsubs 12(B); fmul %st, %st(1); \
     fdivrs 16(B); faddp; fmuls 20(B); fsts 0x200(B); fstpl 0x208(B)",
    // the entry stack's top read first (empty, 1.0, or a kept 80-bit value: see PREFIXES)
    "fld %st(0); fmull 0x40(B); faddp; fsqrt; fstpl 0x200(B)",
    // per-op instructions (FSIN ends runs) reading ST(i) right before and after a run, under
    // the carry levers
    "fldl 0x40(B); fsin; fld %st(0); fmull 0x48(B); faddl 0x50(B); fadd %st(1), %st; fsin; \
     fadd %st(1), %st; fstpl 0x200(B); fstpl 0x208(B)",
    // per-op instructions right after a run's join that would take carried state (TOP, tags,
    // the stack copies) from the instruction before them
    "fldl 0x40(B); fldl 0x48(B); fxch; fmul %st(1), %st; faddl 0x50(B); fstl 0x200(B); \
     fadd %st(1), %st; fistpl 0xd8(B); fistpl 0xdc(B)",
    "fldl 0x40(B); fldl 0x48(B); fldl 0x50(B); fxch %st(2); fmul %st(1), %st; fdivp; \
     fsubrl 0x58(B); fstl 0x200(B); fxch; fadd %st(1), %st; fistpl 0xd8(B); fistpl 0xdc(B)",
    // guest flags live across a run (set before it, read after it)
    "cmp $5, %ecx; fldl 0x40(B); fmull 0x48(B); faddl 0x50(B); fstpl 0x200(B); setb %al; \
     sete %dl; fldl 0x58(B); fmull 0x60(B); fsubl 0x68(B); fstpl 0x208(B); setbe %cl",
];

/// Prefixes: none; SW.PE set by an inexact division (1/3); a stack six deep (pushes overflow);
/// 1/3 computed at 64-bit precision (a kept 80-bit value in ST(0)).
const PREFIXES: &[&str] = &[
    "",
    "fld1; fdivl 0xe0(B); fstp %st(0); nop; ",
    "fldz; fld1; fldz; fld1; fldz; fld1; ",
    "fldcw 0x3f2(B); fld1; fdivl 0xe0(B); fldcw 0x3f0(B); ",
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

/// One run: (the result or fault, the x87 state, the control/status word).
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
        name: "x87_f64",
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
    // (an exact copy whose mask bits are clear is never read: the interpreter leaves stale ones
    // where generated code clears them)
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
        fault_addr: c.fault_addr,
        mxcsr: c.mxcsr as u64,
    }
}

struct Out {
    r: Result<(Snap, Vec<u8>), Fault>,
    x87: String,
    cw_sw: u32,
    rip: u64,
    fault_addr: u64,
    mxcsr: u64,
}

/// `a` (the interpreter, or the per-op JIT when `exact`) against `b` (a JIT): the same state;
/// MXCSR exactly when `exact`, else a superset of the interpreter's flags (the x87 fast paths
/// leave the host's PE in MXCSR, as tests/i386_jit.rs accepts).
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
            // (the address of a page fault; the interpreter leaves it 0 for a float exception,
            // generated code puts the RIP there)
            if *f == Fault::PageFault {
                assert_eq!(a.fault_addr, b.fault_addr, "{what}: fault address");
            }
            if exact {
                assert_eq!(a.mxcsr, b.mxcsr, "{what}: MXCSR at the fault");
            }
        }
        (x, y) => panic!("{what}: {:?} vs {:?}", x.as_ref().err(), y.as_ref().err()),
    }
    assert_eq!((&a.x87, a.cw_sw), (&b.x87, b.cw_sw), "{what}: x87 state");
}

fn pick64(rng: &mut Rng, special: bool) -> f64 {
    let sign = if rng.below(2) == 0 { 1.0 } else { -1.0 };
    if special {
        return match rng.below(20) {
            0 => 0.0,
            1 => -0.0,
            2 => f64::from_bits(rng.below(1 << 52) + 1),
            3 => sign * f64::MAX,
            4 => sign * 1e300,
            5 => sign * 1e-300,
            6 => sign * f64::MIN_POSITIVE,
            7 => f64::MIN_POSITIVE * (1.0 + f64::EPSILON),
            8 => f64::INFINITY,
            9 => f64::NEG_INFINITY,
            10 => f64::NAN,
            11 => f64::from_bits(0xfff8_0000_0000_1234),
            12 => sign * f32::MAX as f64,
            13 => sign * f32::MIN_POSITIVE as f64 * 0.75,
            14 => sign * 2f64.powi(-149),
            15 => sign * 2f64.powi(1023) * 1.5,
            16 => sign * (1u64 << 53) as f64,
            17 => sign * 16_777_217.0,
            18 => sign * 2f64.powi(-1030) * 1.25,
            _ => sign * 1e-310,
        };
    }
    let m = 1.0 + (rng.below(1 << 52) as f64) / (1u64 << 52) as f64;
    // (half of them 24-bit: the single-precision code's operands)
    let m = if rng.below(2) == 0 {
        (m as f32) as f64
    } else {
        m
    };
    sign * m * 2f64.powi(rng.below(40) as i32 - 20)
}

fn pick32(rng: &mut Rng, special: bool) -> f32 {
    let sign = if rng.below(2) == 0 { 1.0 } else { -1.0 };
    if special {
        return match rng.below(12) {
            0 => 0.0,
            1 => -0.0,
            2 => f32::from_bits(rng.below(1 << 23) as u32 + 1),
            3 => sign * f32::MAX,
            4 => sign * f32::MIN_POSITIVE,
            5 => f32::INFINITY,
            6 => f32::NEG_INFINITY,
            7 => f32::NAN,
            8 => sign * 1e30,
            9 => sign * 1e-30,
            10 => sign * 16_777_215.0,
            _ => sign * 3.0e38,
        };
    }
    let m = 1.0 + (rng.below(1 << 23) as f32) / (1u32 << 23) as f32;
    sign * m * 2f32.powi(rng.below(24) as i32 - 12)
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
        let v: i32 = match rng.below(4) {
            0 => rng.u64() as i32,
            1 => (rng.u64() % 2001) as i32 - 1000,
            2 => (1 << 24) + 1,
            _ => (rng.u64() % 65536) as i32 - 32768,
        };
        d[0xc0 + 4 * k..0xc4 + 4 * k].copy_from_slice(&v.to_le_bytes());
        let h: i16 = if sp(rng) {
            0
        } else {
            (rng.u64() % 200) as i16 - 100
        };
        d[0xd0 + 2 * k..0xd2 + 2 * k].copy_from_slice(&h.to_le_bytes());
    }
    d[0xe0..0xe8].copy_from_slice(&3.0f64.to_le_bytes());
    d[0x3f0..0x3f2].copy_from_slice(&cw.to_le_bytes());
    d[0x3f2..0x3f4].copy_from_slice(&0x37fu16.to_le_bytes());
    d
}

/// The default, xtajit's x87 levers, and xtajit's all-on set (native FPCR, hardware
/// float exceptions, exact fault flags, every control-transfer lever), the last only under
/// masked x87 exceptions (`all_on`).
fn configs(all_on: bool) -> Vec<(&'static str, Config)> {
    let t1 = Config::default().with_levers("x87_t1").unwrap();
    let mut v = vec![("default", Config::default()), ("x87_t1", t1)];
    if all_on {
        v.push((
            "all-on",
            Config {
                native_fpcr: true,
                ec_ret_slot: true,
                fault_flags: true,
                split_lock_exact: true,
                fp_exceptions: vmmate_x86::fpx::Switch::On,
                ..t1.with_levers("every").unwrap()
            },
        ));
    }
    v
}

/// Interpreter, the per-op JIT and the JIT with double runs, from the same state.
fn check(bits32: bool, body: &str, d: &[u8], mxcsr: u64, what: &str) {
    let code = asm(body, bits32);
    let i = run(bits32, &code, d, mxcsr, Mode::Interp, Config::default());
    let cw = u16::from_le_bytes([d[0x3f0], d[0x3f1]]);
    for (name, cfg) in configs(cw & 0x3f == 0x3f) {
        let off = run(bits32, &code, d, mxcsr, Mode::Jit, cfg);
        let on = run(
            bits32,
            &code,
            d,
            mxcsr,
            Mode::Jit,
            Config {
                x87_f64: true,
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
            &format!("{what} [{name}] interpreter vs f64"),
            &i,
            &on,
            false,
        );
        agree(&format!("{what} [{name}] per-op vs f64"), &off, &on, true);
    }
}

fn differential(bits32: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    // X87_F64_SAMPLES=n: every precision, rounding control and three exception masks (the
    // served controls 6n times, the others n times); unset: the served controls (0x27f, 0x07f)
    // twice and two others drawn at random per body and prefix (the pregate's budget: its
    // debug build under qemu)
    let samples: Option<u64> = std::env::var("X87_F64_SAMPLES")
        .ok()
        .and_then(|v| v.parse().ok());
    let served = |cw: u16| cw & 0xd3f == 0x3f && cw & 0x200 != 0 || cw & 0xf3f == 0x3f;
    let all: Vec<u16> = (0..4u16)
        .flat_map(|pc| {
            (0..4u16).flat_map(move |rc| {
                [0x3fu16, 0x1f, 0x3b].map(|mask| 0x40 | mask | pc << 8 | rc << 10)
            })
        })
        .collect();
    let (runs0, rb0) = (
        jit::X87_F64_RUNS.load(Relaxed),
        jit::X87_F64_ROLLBACKS.load(Relaxed),
    );
    let mut rng = Rng(0x87f6_4000 + bits32 as u64);
    let mut cases = 0;
    for (b, body) in BODIES.iter().enumerate() {
        for (p, pre) in PREFIXES.iter().enumerate() {
            let src = format!("fldcw 0x3f0(B); {pre}{body}");
            let controls: Vec<(u16, u64)> = match samples {
                Some(n) => all
                    .iter()
                    .map(|&cw| (cw, if served(cw) { 6 * n } else { n }))
                    .collect(),
                None => {
                    let others: Vec<u16> = all.iter().copied().filter(|&cw| !served(cw)).collect();
                    let mut v = vec![(0x27f, 2), (0x07f, 2)];
                    for _ in 0..2 {
                        v.push((others[rng.below(others.len() as u64) as usize], 1));
                    }
                    v
                }
            };
            for (cw, n) in controls {
                for s in 0..n {
                    // half all ordinary operands, half with edges among them
                    let d = data(&mut rng, cw, if s % 2 == 0 { 0 } else { 4 });
                    let mxcsr = [0x1f80u64, 0x1fa0, 0x1f90, 0x1fa1][rng.below(4) as usize];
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
    let (runs, rb) = (
        jit::X87_F64_RUNS.load(Relaxed),
        jit::X87_F64_ROLLBACKS.load(Relaxed),
    );
    eprintln!(
        "x87_f64 differential bits32 {bits32}: {cases} cases, runs {} rollbacks {}",
        runs - runs0,
        rb - rb0
    );
    assert!(runs > runs0, "no double run translated");
    assert!(rb > rb0, "no rollback taken");
}

#[test]
fn x87_f64_matches_i386() {
    if testkit::skip_i386() {
        return;
    }
    differential(true);
}

#[test]
fn x87_f64_matches_x64() {
    differential(false);
}

/// Clean runs (ordinary operands, 53- and 24-bit precision, PE set or MXCSR clear) take no
/// rollback.
#[test]
fn x87_f64_clean_runs_do_not_roll_back() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let mut rng = Rng(0xc1ea);
    for (b, body) in BODIES.iter().enumerate() {
        for cw in [0x27fu16, 0x07f] {
            for mxcsr in [0x1f80u64, 0x1fa0] {
                let mut d = data(&mut rng, cw, 0);
                // (positive operands: a square root of a negative leaves by design; 24-bit
                // doubles: a wider operand leaves a run at 24-bit precision by design)
                for k in 0..16 {
                    d[4 * k + 3] &= 0x7f;
                    let at = 0x40 + 8 * k;
                    let v = f64::from_le_bytes(d[at..at + 8].try_into().unwrap());
                    let v = (v.abs() as f32) as f64;
                    d[at..at + 8].copy_from_slice(&v.to_le_bytes());
                }
                let src = format!("fldcw 0x3f0(B); fld1; fdivl 0xe0(B); fstp %st(0); nop; {body}");
                let code = asm(&src, false);
                let rb0 = jit::X87_F64_ROLLBACKS.load(Relaxed);
                let on = run(
                    false,
                    &code,
                    &d,
                    mxcsr,
                    Mode::Jit,
                    Config {
                        x87_f64: true,
                        ..Config::default()
                    },
                );
                let off = run(false, &code, &d, mxcsr, Mode::Jit, Config::default());
                agree(&format!("clean body {b} cw {cw:#x}"), &off, &on, true);
                // (integer operands can be wider than 24 bits: those runs leave at 24-bit
                // precision by design)
                if b != 4 {
                    assert_eq!(
                        jit::X87_F64_ROLLBACKS.load(Relaxed),
                        rb0,
                        "clean body {b} cw {cw:#x} mxcsr {mxcsr:#x}: rolled back"
                    );
                }
            }
        }
    }
}

/// A page fault inside a run (a memory operand after an infinity met earlier in it) and on its
/// last store: raised from the per-op code with its state (the bare interpreter does not catch
/// guest faults: the per-op JIT is the reference).
#[test]
fn x87_f64_fault_in_run() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let bodies = [
        "fldcw 0x3f0(B); fld1; fdivl 0xe0(B); fstp %st(0); nop; mov $0x10, %eax; fldl 0x40(B); \
         fmull 0x48(B); faddl 0x50(B); faddl (%eax); fmull 0x58(B); fstpl 0x200(B)",
        "fldcw 0x3f0(B); fld1; fdivl 0xe0(B); fstp %st(0); nop; mov $0x10, %eax; fldl 0x40(B); \
         fmull 0x48(B); faddl 0x50(B); fstpl (%eax)",
    ];
    for body in bodies {
        let code = asm(body, true);
        for x in [f64::INFINITY, 3.0, f64::NAN, 1e300] {
            for cw in [0x27fu16, 0x07f] {
                let mut rng = Rng(0xfa17);
                let mut d = data(&mut rng, cw, 0);
                d[0x48..0x50].copy_from_slice(&x.to_le_bytes());
                let rb0 = jit::X87_F64_ROLLBACKS.load(Relaxed);
                let off = run(true, &code, &d, 0x1fa0, Mode::Jit, Config::default());
                let on = run(
                    true,
                    &code,
                    &d,
                    0x1fa0,
                    Mode::Jit,
                    Config {
                        x87_f64: true,
                        ..Config::default()
                    },
                );
                assert_eq!(on.r.as_ref().err(), Some(&Fault::PageFault), "{body} {x}");
                agree(&format!("{body} {x} cw {cw:#x} per-op"), &off, &on, true);
                assert!(
                    jit::X87_F64_ROLLBACKS.load(Relaxed) > rb0,
                    "{body} {x}: the fault did not roll back"
                );
            }
        }
    }
}

/// With the switch off no double run is translated (tests/x87_f64_code.rs compares the code
/// itself with another build's); with it on, every body here has one.
#[test]
fn x87_f64_off_translates_no_run() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    for body in BODIES {
        let code = asm(&format!("fldcw 0x3f0(B); {body}"), false);
        for (name, cfg) in configs(true) {
            for on in [false, true] {
                // SAFETY: the window's code region, under the lock.
                unsafe {
                    let c = std::slice::from_raw_parts_mut(w.code as *mut u8, code.len() + 16);
                    c.fill(0xcc);
                    c[..code.len()].copy_from_slice(&code);
                }
                let r0 = jit::X87_F64_RUNS.load(Relaxed);
                let mut j = jit::Jit::new(Config { x87_f64: on, ..cfg });
                jit::test_translate_words(&mut j, w.code).expect("translates");
                let n = jit::X87_F64_RUNS.load(Relaxed) - r0;
                assert_eq!(n > 0, on, "{body} [{name}] switch {on}: {n} runs");
            }
        }
    }
}

/// 24-bit precision with operands wider than 24 bits, built so that rounding the exact result to
/// 53 bits first lands on a 24-bit midpoint (1 + 2^-24 + 2^-60: RN24 gives 1 + 2^-23, RN24(RN53)
/// gives 1): no host flag tells the double result from x87's, so the operand guard must catch
/// it. Through FLD m64, FADD m64, FIMUL m32 and a register read first (each in a run of two
/// arithmetic operations at least); and a product exact in doubles but not at 24 bits with
/// MXCSR.PE clear.
#[test]
fn x87_f64_pc24_double_rounding() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let tie = 1.0 + 2f64.powi(-24);
    let bodies = [
        "fldl 0x40(B); fadds 0(B); fmuls 4(B); fstpl 0x200(B)",
        "flds 0(B); faddl 0x40(B); fmuls 4(B); fstpl 0x200(B)",
        "fldl 0x40(B); mov %eax, %ecx; fadds 0(B); fmuls 4(B); fstpl 0x200(B)",
        "flds 4(B); fimull 0xc0(B); fadds 8(B); fnstsw %ax; fstpl 0x200(B)",
        "flds 12(B); fmuls 12(B); fadds 0(B); fnstsw %ax; fstps 0x200(B)",
    ];
    let mut cases = 0;
    let widths = testkit::guest_widths();
    let rb0 = jit::X87_F64_ROLLBACKS.load(Relaxed);
    for body in bodies {
        for pre in ["", "fld1; fdivl 0xe0(B); fstp %st(0); nop; "] {
            for sign in [1.0f64, -1.0] {
                for mxcsr in [0x1f80u64, 0x1fa0] {
                    let mut d = data(&mut Rng(1), 0x07f, 0);
                    d[0..4].copy_from_slice(&(sign as f32 * 2f32.powi(-60)).to_le_bytes());
                    d[4..8].copy_from_slice(&1.0f32.to_le_bytes());
                    d[8..12].copy_from_slice(&(sign as f32 * 0.5).to_le_bytes());
                    d[12..16].copy_from_slice(&(1.0f32 + 2f32.powi(-20)).to_le_bytes());
                    d[0x40..0x48].copy_from_slice(&(sign * tie).to_le_bytes());
                    d[0xc0..0xc4].copy_from_slice(&((1 << 24) + 1i32).to_le_bytes());
                    for &bits32 in widths {
                        let src = format!("fldcw 0x3f0(B); {pre}{body}");
                        check(
                            bits32,
                            &src,
                            &d,
                            mxcsr,
                            &format!("{src} sign {sign} mxcsr {mxcsr:#x}"),
                        );
                        cases += 1;
                    }
                }
            }
        }
    }
    eprintln!("x87_f64_pc24_double_rounding: {cases} cases");
    assert!(
        jit::X87_F64_ROLLBACKS.load(Relaxed) > rb0,
        "no rollback taken"
    );
}
