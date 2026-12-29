//! `Config::x87_fpcr_free` (`VMMATE_X86_X87_FPCRFREE`): x87 moves outside runs
//! (FLD/FST/FSTP m64, FLD ST(i), FST/FSTP ST(i), FXCH) open no FPCR zone and run under the guest's
//! FPCR, with integer NaN screens. Each body crosses into SSE work so that the zone is closed when
//! the moves come; every 80-bit class (zeros, denormals, infinities, quiet and signalling NaNs, a
//! kept value), doubles with a signalling NaN and a denormal, an empty stack, under MXCSR's
//! default, FTZ|DAZ, FTZ alone (FPCR.IDE), DAZ alone, RC toward zero and IM unmasked, and the
//! x87 control words 0x27f, 0x37f and 0x27e (IM unmasked): against the interpreter and the switch
//! off: the x87 state, MXCSR, memory and the fault.

use vmmate_x86::jit::{self, Config};
use vmmate_x86::testkit::{self, Case, Snap};
use vmmate_x86::{Fault, Mode};

/// Data: 80-bit values at 0x40 (ST(1) when both load) and 0x50, doubles at 0x80 and 0x88, the
/// control word at 0x3f0; stores at 0x200...
const BODIES: &[&str] = &[
    // the ftol helper: FSTP m64 then CVTTSD2SI of it
    "fldl 0x80(B); fstpl 0x200(B); cvttsd2si 0x200(B), %eax; fldl 0x88(B); fstpl 0x208(B); \
     cvttsd2si 0x208(B), %ecx",
    // 80-bit values (NaNs, infinities, denormals, kept) stored as m64 after SSE work
    "fldt 0x50(B); addsd %xmm1, %xmm0; fstl 0x208(B); mulsd %xmm1, %xmm0; fstpl 0x210(B)",
    // register moves and FXCH between SSE instructions
    "fldt 0x40(B); fldt 0x50(B); addsd %xmm1, %xmm0; fxch %st(1); fld %st(1); \
     mulsd %xmm1, %xmm0; fst %st(2); fstp %st(1); addsd %xmm1, %xmm0; fstpl 0x210(B); \
     fstpl 0x218(B)",
    "fldl 0x80(B); fldl 0x88(B); addsd %xmm1, %xmm0; fstp %st(1); fld %st(0); \
     subsd %xmm1, %xmm0; fxch; fstpl 0x200(B); fstpl 0x208(B)",
    // an empty stack (stack faults: IE|SF, masked or #MF)
    "addsd %xmm1, %xmm0; fstpl 0x200(B); fld %st(1); fxch %st(3); fst %st(2)",
    // a move, then arithmetic (which opens the zone) in the same block
    "fldl 0x80(B); addsd %xmm1, %xmm0; fldl 0x88(B); fmul %st(1), %st; fstpl 0x200(B); \
     fstpl 0x208(B)",
];

const ONE: (u64, u16) = (1 << 63, 0x3fff);
const VALS: &[(u64, u16)] = &[
    ONE,
    (1 << 63, 0xbfff),               // -1
    (0, 0x8000),                     // -0
    (1 << 63, 0x3c01),               // a double's smallest normal
    (1 << 63, 0x3bf0),               // below a double's range (a denormal as m64: UE/PE)
    (1, 0),                          // an x87 denormal (DE)
    (1 << 63, 0x7fff),               // +inf
    (1 << 63, 0xffff),               // -inf
    (0xc000_0000_0000_0123, 0x7fff), // QNaN with a payload
    (0xa000_0000_0000_0000, 0x7fff), // SNaN
    ((1 << 63) | 1, 0x3fff),         // 1 + 2^-63: a kept value
];

const DBLS: &[u64] = &[
    0x3ff8_0000_0000_0000, // 1.5
    0x8000_0000_0000_0000, // -0
    0x0000_0000_0001_2345, // a denormal
    0x7ff0_0000_0000_0000, // +inf
    0xfff8_0000_0000_0007, // QNaN (negative)
    0x7ff4_0000_0000_0001, // SNaN
    0x4330_0000_0000_0001, // 2^52 + 1
];

const MXCSRS: &[u64] = &[0x1f80, 0x9fc0, 0x9f80, 0x1fc0, 0x7f80, 0x1f00];
const CWS: &[u16] = &[0x27f, 0x37f, 0x27e];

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
    mxcsr: u64,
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
        name: "x87_fpcr_free",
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
        mxcsr: c.mxcsr as u64,
    }
}

/// `a` (the reference) against `b`: the same state; MXCSR exactly when `exact`, else a
/// superset of the reference's flags (the x87 fast paths leave the host's PE).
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
            if exact {
                assert_eq!(a.mxcsr, b.mxcsr, "{what}: MXCSR at the fault");
            }
        }
        (x, y) => panic!("{what}: {:?} vs {:?}", x.as_ref().err(), y.as_ref().err()),
    }
    assert_eq!((&a.x87, a.cw_sw), (&b.x87, b.cw_sw), "{what}: x87 state");
}

/// (name, the switch off, on): the shipping levers (allon.txt, the hardware FP trap path
/// included) and the per-op code alone.
fn configs(bits32: bool) -> Vec<(&'static str, Config, Config)> {
    let t1 = Config::default().with_levers("x87_t1").unwrap();
    let a = Config {
        native_fpcr: true,
        fault_flags: true,
        fp_exceptions: vmmate_x86::fpx::Switch::On,
        x87_f64: true,
        x87_range: true,
        x87_static: true,
        x87_static_arith: true,
        x87_short: true,
        x87_g1: true,
        x87_neon: true,
        x87_neon_zone: true,
        x87_neon_fcomi: true,
        bits32,
        ..t1.with_levers("every").unwrap()
    };
    let perop = Config {
        x87_f64: false,
        x87_static: false,
        x87_static_arith: false,
        x87_short: false,
        x87_g1: false,
        x87_neon_zone: false,
        ..a
    };
    let on = |c: Config| Config {
        x87_fpcr_free: true,
        ..c
    };
    vec![("all-on", a, on(a)), ("per-op", perop, on(perop))]
}

fn data(st1: (u64, u16), st0: (u64, u16), d1: u64, d0: u64, cw: u16) -> Vec<u8> {
    let mut d = vec![0u8; 0x400];
    d[0x40..0x48].copy_from_slice(&st1.0.to_le_bytes());
    d[0x48..0x4a].copy_from_slice(&st1.1.to_le_bytes());
    d[0x50..0x58].copy_from_slice(&st0.0.to_le_bytes());
    d[0x58..0x5a].copy_from_slice(&st0.1.to_le_bytes());
    d[0x80..0x88].copy_from_slice(&d1.to_le_bytes());
    d[0x88..0x90].copy_from_slice(&d0.to_le_bytes());
    d[0x3f0..0x3f2].copy_from_slice(&cw.to_le_bytes());
    d
}

fn differential(bits32: bool) {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let mut cases = 0;
    for (bn, t) in BODIES.iter().enumerate() {
        let dbl = t.starts_with("fldl");
        let n = if dbl { DBLS.len() } else { VALS.len() };
        for a in 0..n {
            for b in 0..n {
                // (the ftol body's pairs: every one; the others: a third of them)
                if bn != 0 && (a + 2 * b + bn) % 3 != 0 {
                    continue;
                }
                for (ci, &cw) in CWS.iter().enumerate() {
                    let mx = MXCSRS[(a + b + ci + bn) % MXCSRS.len()];
                    let d = if dbl {
                        data(ONE, ONE, DBLS[a], DBLS[b], cw)
                    } else {
                        data(VALS[a], VALS[b], 0, 0, cw)
                    };
                    let what = format!("body {bn} pair ({a},{b}) cw {cw:#x} mxcsr {mx:#x}");
                    let mut code = asm(t, bits32);
                    if cw != 0x37f {
                        let mut p = asm("fldcw 0x3f0(B)", bits32);
                        p.extend_from_slice(&code);
                        code = p;
                    }
                    let i = run(bits32, &code, &d, mx, Mode::Interp, Config::default());
                    for (name, off, on) in configs(bits32) {
                        let x = run(bits32, &code, &d, mx, Mode::Jit, off);
                        let y = run(bits32, &code, &d, mx, Mode::Jit, on);
                        agree(&format!("{what} [{name}] interpreter vs on"), &i, &y, false);
                        agree(&format!("{what} [{name}] off vs on"), &x, &y, true);
                        cases += 1;
                    }
                }
            }
        }
    }
    eprintln!("x87_fpcr_free differential (bits32 {bits32}): {cases} cases");
}

#[test]
fn x87_fpcr_free_matches_x64() {
    differential(false);
}

#[test]
fn x87_fpcr_free_matches_i386() {
    if testkit::skip_i386() {
        return;
    }
    differential(true);
}
