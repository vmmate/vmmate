//! `Config::x87_window` (`VMMATE_X86_X87_WINDOW`): an x87 FADD/FSUB/FMUL/FDIV fast
//! path outside runs tests its result's exponent once (2^-900 <= |r| < 2^1023; FADD/FSUB only
//! the upper bound) instead of its tiny-result and overflow screens. Each body puts SSE work
//! between its x87 operations, so that no run takes them. Operands at and around the window's
//! bounds (products and quotients at 2^-900 and 2^-901, results at 2^1023 and just below it,
//! overflows to infinity, sums that round up to 2^1023 at 24-bit precision or under a directed
//! RC), zeros, denormals, the double's extremes, infinities and NaNs, under the control words
//! 0x37f, 0x27f, 0x07f (24-bit), 0xa7f (RC up), 0x67f (RC down), 0x277 (OE unmasked) and 0x26f
//! (UE unmasked) and three MXCSRs: against the interpreter and the switch off: the x87 state,
//! MXCSR, memory and the fault.

use vmmate_x86::jit::{self, Config};
use vmmate_x86::testkit::{self, Case, Snap};
use vmmate_x86::{Fault, Mode};

/// Data: doubles at 0x80 and 0x88, the control word at 0x3f0; stores at 0x200.
const BODIES: &[&str] = &[
    // FMUL m64
    "fldl 0x80(B); addsd %xmm1, %xmm0; fmull 0x88(B); mulsd %xmm1, %xmm0; fstpl 0x200(B)",
    // FMUL ST(1), then FADDP
    "fldl 0x80(B); fldl 0x88(B); addsd %xmm1, %xmm0; fmul %st(1), %st; mulsd %xmm1, %xmm0; \
     faddp; addsd %xmm1, %xmm0; fstpl 0x200(B)",
    // FADD, FSUB and FSUBR m64
    "fldl 0x80(B); addsd %xmm1, %xmm0; faddl 0x88(B); subsd %xmm1, %xmm0; fsubl 0x88(B); \
     mulsd %xmm1, %xmm0; fsubrl 0x80(B); fstpl 0x200(B)",
    // FDIV and FDIVR m64, FMULP
    "fldl 0x80(B); addsd %xmm1, %xmm0; fdivl 0x88(B); mulsd %xmm1, %xmm0; fdivrl 0x88(B); \
     fldl 0x88(B); addsd %xmm1, %xmm0; fmulp; addsd %xmm1, %xmm0; fstpl 0x200(B)",
];

const DBLS: &[u64] = &[
    0x3ff8_0000_0000_0000, // 1.5
    0xbfe8_0000_0000_0000, // -0.75
    0x3fd5_5555_5555_5555, // 1/3
    0x23d0_0000_0000_0000, // 2^-450 (its square: 2^-900, the window's lower bound)
    0x23c0_0000_0000_0000, // 2^-451
    0xa3d8_0000_0000_0000, // -1.5 * 2^-450
    0x39b0_0000_0000_0000, // 2^-100
    0x4630_0000_0000_0000, // 2^100
    0x5fe0_0000_0000_0000, // 2^511 (its product with 2^512: 2^1023, the upper bound)
    0x5ff0_0000_0000_0000, // 2^512
    0x5fef_ffff_ffff_ffff, // (2 - 2^-52) * 2^511
    0x7fd0_0000_0000_0000, // 2^1022
    0xffdf_ffff_ffff_ffff, // -(2 - 2^-52) * 2^1022
    0x7fef_ffff_ffff_ffff, // the largest double
    0x0010_0000_0000_0000, // the smallest normal
    0x0000_0000_0000_0001, // the smallest denormal
    0x0000_0000_0000_0000, // +0
    0x8000_0000_0000_0000, // -0
    0x7ff0_0000_0000_0000, // +inf
    0x7ff8_0000_0000_0000, // QNaN
];

const MXCSRS: &[u64] = &[0x1f80, 0x9fc0, 0x1f00];
const CWS: &[u16] = &[0x37f, 0x27f, 0x07f, 0xa7f, 0x67f, 0x277, 0x26f];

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
        name: "x87_window",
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
        x87_fpcr_free: true,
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
        x87_screen_run: false,
        ..a
    };
    let on = |c: Config| Config {
        x87_window: true,
        ..c
    };
    vec![("all-on", a, on(a)), ("per-op", perop, on(perop))]
}

fn data(d1: u64, d0: u64, cw: u16) -> Vec<u8> {
    let mut d = vec![0u8; 0x400];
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
        for a in 0..DBLS.len() {
            for b in 0..DBLS.len() {
                for (ci, &cw) in CWS.iter().enumerate() {
                    // (every pair under 0x27f and 0x07f, a third of them under the others)
                    if !matches!(cw, 0x27f | 0x07f) && (a + 2 * b + bn + ci) % 3 != 0 {
                        continue;
                    }
                    let mx = MXCSRS[(a + b + ci + bn) % MXCSRS.len()];
                    let d = data(DBLS[a], DBLS[b], cw);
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
    eprintln!("x87_window differential (bits32 {bits32}): {cases} cases");
}

#[test]
fn x87_window_matches_x64() {
    differential(false);
}

#[test]
fn x87_window_matches_i386() {
    if testkit::skip_i386() {
        return;
    }
    differential(true);
}
