//! FST/FSTP m64 under an unmasked underflow exception (CW UM clear): a nonzero value below the
//! double's normal range underflows on the store, so x87 raises #U (pending: ES and B set) and
//! leaves the destination and the stack as they were, exact or not. The JIT's m64 store fast
//! path stored such a double denormal. Bodies store a register holding a double
//! denormal, the smallest normal, zeros, a normal value, an infinity and a NaN, in the x87 zone
//! (after arithmetic) and outside it (after SSE work, `Config::x87_fpcr_free`), FST and FSTP, under
//! UE unmasked (0x26f, 0x26e with IE too, 0x36f at 64-bit precision) and masked (0x27f), three
//! MXCSRs: the per-op code and the shipping levers against the interpreter.

use vmmate_x86::jit::{self, Config};
use vmmate_x86::testkit::{self, Case, Snap};
use vmmate_x86::{Fault, Mode};

/// Data: doubles at 0x80 and 0x88, the control word at 0x3f0; stores at 0x200.
const BODIES: &[&str] = &[
    "fldl 0x80(B); fstpl 0x200(B)",
    "fldl 0x80(B); addsd %xmm1, %xmm0; fstl 0x200(B); mulsd %xmm1, %xmm0; fstpl 0x208(B)",
    "fldl 0x88(B); fldl 0x80(B); fmul %st(1), %st; fstl 0x200(B); fxch; fstpl 0x208(B); \
     fstpl 0x210(B)",
    "fldl 0x80(B); fld %st(0); fstpl 0x200(B); fwait; fstpl 0x208(B)",
];

const DBLS: &[u64] = &[
    0x0000_0000_0000_0001, // the smallest denormal
    0x000f_ffff_ffff_ffff, // the largest denormal
    0x8000_0000_0000_0123, // a negative denormal
    0x0010_0000_0000_0000, // the smallest normal
    0x0000_0000_0000_0000, // +0
    0x8000_0000_0000_0000, // -0
    0x3ff8_0000_0000_0000, // 1.5
    0x7ff0_0000_0000_0000, // +inf
    0x7ff8_0000_0000_0000, // QNaN
];
const ONE: u64 = 0x3ff0_0000_0000_0000;

const MXCSRS: &[u64] = &[0x1f80, 0x9fc0, 0x1f00];
const CWS: &[u16] = &[0x26f, 0x26e, 0x36f, 0x27f];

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
        name: "x87_st64_ue",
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

/// The shipping levers (allon.txt, the hardware FP trap path included) and the per-op code
/// alone.
fn configs(bits32: bool) -> Vec<(&'static str, Config)> {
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
        x87_window: true,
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
    let free_off = Config {
        x87_fpcr_free: false,
        ..perop
    };
    vec![("all-on", a), ("per-op", perop), ("per-op zone", free_off)]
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
        for (a, &v) in DBLS.iter().enumerate() {
            for (ci, &cw) in CWS.iter().enumerate() {
                let mx = MXCSRS[(a + ci + bn) % MXCSRS.len()];
                let d = data(v, ONE, cw);
                let what = format!("body {bn} value {v:#x} cw {cw:#x} mxcsr {mx:#x}");
                let mut code = asm("fldcw 0x3f0(B)", bits32);
                code.extend_from_slice(&asm(t, bits32));
                let i = run(bits32, &code, &d, mx, Mode::Interp, Config::default());
                for (name, c) in configs(bits32) {
                    let y = run(bits32, &code, &d, mx, Mode::Jit, c);
                    agree(
                        &format!("{what} [{name}] interpreter vs JIT"),
                        &i,
                        &y,
                        false,
                    );
                    cases += 1;
                }
            }
        }
    }
    eprintln!("x87_st64_ue differential (bits32 {bits32}): {cases} cases");
}

#[test]
fn x87_st64_ue_matches_x64() {
    differential(false);
}

#[test]
fn x87_st64_ue_matches_i386() {
    if testkit::skip_i386() {
        return;
    }
    differential(true);
}
