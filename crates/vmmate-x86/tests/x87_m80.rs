//! FLD m80 / FSTP m80 against Rosetta: doubles stored as extended and loaded back, and 80-bit
//! patterns (exact doubles, extra mantissa bits, zeros, the double range's edges, infinities,
//! NaNs) loaded and stored again or narrowed to a double (extended denormals and values
//! outside the double range are a known model limit of the interpreter: not here), in the interpreter and in the JIT, whose native path takes the values a double holds
//! exactly (80-bit local variables; one program ran 88 K FLD/FSTP m80).

use vmmate_x86::Mode;
use vmmate_x86::jit::Config;
use vmmate_x86::testkit::{self, Case, GoldenOracle, Rng};

const SRC: &str = "
    .globl _f
    _f:
    fninit
    fldl (%rsi)
    fstpt (%rdi)
    fldt (%rdi)
    fstpl 16(%rdi)
    fldt 0x20(%rsi)
    fstpt 32(%rdi)
    fldt 0x20(%rsi)
    fstpl 48(%rdi)
    fnstsw 56(%rdi)
    fldt 0x20(%rsi)
    fldl (%rsi)
    fxch
    fstpt 64(%rdi)
    fstpt 80(%rdi)
    fnstsw 96(%rdi)
    .globl _end
    _end:
";

fn double(rng: &mut Rng) -> f64 {
    let sign = if rng.below(2) == 0 { 1.0 } else { -1.0 };
    match rng.below(8) {
        0 => 0.0 * sign,
        1 => sign * f64::from_bits(rng.u64() & 0x000f_ffff_ffff_ffff), // denormal
        2 => sign * f64::INFINITY,
        3 => f64::from_bits(0x7ff8_0000_0000_0000 | rng.below(1 << 40)),
        4 => sign * (rng.below(1000) as f64),
        _ => {
            sign * f64::from_bits(
                (rng.u64() & 0x000f_ffff_ffff_ffff) | ((1 + rng.below(2046)) << 52),
            )
        }
    }
}

fn ext80(rng: &mut Rng) -> [u8; 10] {
    let sign = (rng.below(2) as u16) << 15;
    let (m, e): (u64, u16) = match rng.below(9) {
        // exact doubles
        0..=2 => {
            let e = 16383 - 1022 + rng.below(2046) as u16;
            ((1 << 63) | ((rng.u64() >> 12) << 11), e)
        }
        // extra mantissa bits
        3 => ((1 << 63) | rng.u64(), 16383 - 100 + rng.below(200) as u16),
        // zero, a value at the edges of the double range (narrowing: the slow path)
        4..=5 => (0, 0),
        6 => ((1 << 63) | ((rng.u64() >> 12) << 11), 16383 - 1022),
        7 => ((1 << 63) | ((rng.u64() >> 12) << 11), 16383 + 1023),
        _ => {
            if rng.below(2) == 0 {
                (1 << 63, 0x7fff)
            } else {
                ((1 << 63) | (1 << 62) | rng.below(1 << 30), 0x7fff)
            }
        }
    };
    let mut b = [0u8; 10];
    b[..8].copy_from_slice(&m.to_le_bytes());
    b[8..].copy_from_slice(&(sign | e).to_le_bytes());
    b
}

#[test]
fn fld_fstp_m80_match_rosetta() {
    let _g = testkit::lock();
    let Some(mut oracle) = GoldenOracle::start("x87_m80") else {
        return;
    };
    let obj = testkit::assemble(SRC).expect("assemble");
    let code = obj.func("f");
    let mut failures = Vec::new();
    for seed in 1..=2000u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x80);
        let mut data = vec![0u8; 4096];
        let snap = testkit::random_snap(&mut rng, data.len() as u64);
        let x = double(&mut rng);
        let e = ext80(&mut rng);
        // RSI = data + 0x100, RDI = data + 0x400 (testkit::random_snap)
        data[0x100..0x108].copy_from_slice(&x.to_le_bytes());
        data[0x120..0x12a].copy_from_slice(&e);
        let want = oracle.run(code, &data, &snap).expect("oracle");
        for (mname, mode) in [("interp", Mode::Interp), ("jit", Mode::Jit)] {
            let case = Case {
                name: "m80",
                code,
                data: &data,
                snap,
                flag_mask: 0,
            };
            let got = testkit::run_emulated(&case, mode, Config::default()).expect("emulated");
            let (w, g) = (&want.1[0x400..0x462], &got.1[0x400..0x462]);
            if w != g {
                failures.push(format!(
                    "seed {seed} [{mname}] x {:#018x} e {e:02x?}: rosetta {w:02x?} | emu {g:02x?}",
                    x.to_bits()
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} differences:\n{}",
        failures.len(),
        failures[..failures.len().min(8)].join("\n")
    );
}

/// FLD/FSTP m80 sequences whose values a double does not hold (the JIT's rounding and kept
/// exact value) across the whole double exponent range, at the binade's top (rounding up to
/// the next power of two: the slow path) and halfway cases, the JIT against the interpreter
/// (which matches Rosetta above): stores, status words, and values changed by arithmetic or
/// copied with FLD ST(0) in between (their exact value dropped), and FISTP m64 of such values
/// (integers stored exactly, others through the double, under every rounding control).
#[test]
fn fld_fstp_m80_inexact_jit_matches_interp() {
    let _g = testkit::lock();
    let src = "
        .globl _g
        _g:
        fninit
        fldt 0x20(%rsi)
        fldt 0x30(%rsi)
        fstpt (%rdi)
        fstpt 16(%rdi)
        fldt 0x30(%rsi)
        fstl 32(%rdi)
        fldl (%rsi)
        faddp
        fstpt 48(%rdi)
        fldt 0x20(%rsi)
        fld %st(0)
        fstpt 64(%rdi)
        fstpt 80(%rdi)
        fnstsw 96(%rdi)
        fldt 0x30(%rsi)
        fchs
        fstpt 112(%rdi)
        fnstsw 128(%rdi)
        fldcw 0x40(%rsi)
        fldt 0x30(%rsi)
        fistpq 136(%rdi)
        fldt 0x20(%rsi)
        fistpq 144(%rdi)
        fnstsw 152(%rdi)
        .globl _gend
        _gend:
    ";
    let obj = testkit::assemble(src).expect("assemble");
    let code = obj.func("g");
    let ext = |rng: &mut Rng| -> [u8; 10] {
        let sign = (rng.below(2) as u16) << 15;
        if rng.below(3) == 0 {
            // an integer of 54..64 bits (FISTP m64 stores it exactly), or one bit short of it
            let k = 53 + rng.below(11);
            let m = ((1 << 63) | rng.u64()) >> (63 - k) << (63 - k) | 1 << (63 - k);
            let m = if rng.below(4) == 0 { m | 1 } else { m };
            let mut b = [0u8; 10];
            b[..8].copy_from_slice(&m.to_le_bytes());
            b[8..].copy_from_slice(&(sign | (16383 + k as u16)).to_le_bytes());
            return b;
        }
        let low = match rng.below(4) {
            0 => 0x400,                // halfway
            1 => rng.below(0x800),     // anything
            2 => 0x7ff - rng.below(4), // just below the next double
            _ => 1 + rng.below(0x3ff), // just above the double
        };
        let top = match rng.below(6) {
            0 => u64::MAX >> 11, // the binade's top: rounding up carries
            _ => (1 << 52) | (rng.u64() >> 12),
        };
        let m = top << 11 | low;
        let e = match rng.below(5) {
            0 => 16383 - 1022,
            1 => 16383 + 1023,
            _ => 16383 - 1022 + rng.below(2046) as u16,
        };
        let mut b = [0u8; 10];
        b[..8].copy_from_slice(&m.to_le_bytes());
        b[8..].copy_from_slice(&(sign | e).to_le_bytes());
        b
    };
    let mut failures = Vec::new();
    for seed in 1..=4000u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x81);
        let mut data = vec![0u8; 4096];
        let snap = testkit::random_snap(&mut rng, data.len() as u64);
        let x = double(&mut rng);
        let (a, b) = (ext(&mut rng), ext(&mut rng));
        data[0x100..0x108].copy_from_slice(&x.to_le_bytes());
        data[0x120..0x12a].copy_from_slice(&a);
        data[0x130..0x13a].copy_from_slice(&b);
        // the FISTPs under every rounding control (an exact integer ignores it)
        let cw = 0x037fu16 | (rng.below(4) as u16) << 10;
        data[0x140..0x142].copy_from_slice(&cw.to_le_bytes());
        let case = Case {
            name: "m80x",
            code,
            data: &data,
            snap,
            flag_mask: 0,
        };
        let want = testkit::run_emulated(&case, Mode::Interp, Config::default()).expect("interp");
        let got = testkit::run_emulated(&case, Mode::Jit, Config::default()).expect("jit");
        let (w, g) = (&want.1[0x400..0x49a], &got.1[0x400..0x49a]);
        if w != g {
            failures.push(format!(
                "seed {seed} a {a:02x?} b {b:02x?} x {:#018x}: interp {w:02x?} | jit {g:02x?}",
                x.to_bits()
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} differences:\n{}",
        failures.len(),
        failures[..failures.len().min(8)].join("\n")
    );
}

/// FCHS / FABS of an encoding the x87 does not support (unnormal, pseudo-infinity, pseudo-NaN)
/// loaded with FLD m80, in the interpreter and the JIT: only the sign bit changes, the other 79
/// bits are stored back as loaded. The JIT's native FCHS/FABS work on the double, whose value
/// for such an encoding is the indefinite; its cold path sends kept unsupported encodings to the
/// interpreter (exec_fuzz finding). A deterministic backing for
/// the raised mutation bounds of the FCHS forms (tests/mutation.rs).
#[test]
fn fchs_fabs_of_unsupported_m80_keep_bits() {
    let _g = testkit::lock();
    let src = "
        .globl _u
        _u:
        fninit
        fldt 0x20(%rsi)
        fchs
        fstpt (%rdi)
        fldt 0x20(%rsi)
        fabs
        fstpt 16(%rdi)
        fldt 0x20(%rsi)
        fchs
        fchs
        fstpt 32(%rdi)
        fldt 0x20(%rsi)
        fabs
        fchs
        fstpt 48(%rdi)
        .globl _uend
        _uend:
    ";
    let obj = testkit::assemble(src).expect("assemble");
    let code = obj.func("u");
    // (mantissa, sign|exponent)
    let vals: [(u64, u16); 6] = [
        (0x4000_0000_0000_0000, 0x4000), // unnormal
        (0x1234_5678_9abc_def0, 0xbfff), // negative unnormal
        (0x0000_0000_0000_0001, 0x0001), // unnormal, smallest
        (0x0000_0000_0000_0000, 0x7fff), // pseudo-infinity
        (0x4000_0000_0000_0001, 0xffff), // pseudo-NaN (quiet bit set, integer bit clear)
        (0x0000_0000_0000_0005, 0x7fff), // pseudo-NaN (signalling pattern)
    ];
    let mut failures = Vec::new();
    for (m, se) in vals {
        let mut rng = Rng(0x55 ^ m ^ se as u64);
        let mut data = vec![0u8; 4096];
        let snap = testkit::random_snap(&mut rng, data.len() as u64);
        // RSI = data + 0x100, RDI = data + 0x400 (testkit::random_snap)
        data[0x120..0x128].copy_from_slice(&m.to_le_bytes());
        data[0x128..0x12a].copy_from_slice(&se.to_le_bytes());
        let ext = |se: u16| {
            let mut b = [0u8; 10];
            b[..8].copy_from_slice(&m.to_le_bytes());
            b[8..].copy_from_slice(&se.to_le_bytes());
            b
        };
        let want = [
            ext(se ^ 0x8000),
            ext(se & 0x7fff),
            ext(se),
            ext(se | 0x8000),
        ];
        for (mname, mode) in [("interp", Mode::Interp), ("jit", Mode::Jit)] {
            let case = Case {
                name: "unsupported80",
                code,
                data: &data,
                snap,
                flag_mask: 0,
            };
            let got = testkit::run_emulated(&case, mode, Config::default()).expect("emulated");
            for (k, w) in want.iter().enumerate() {
                let g = &got.1[0x400 + 16 * k..0x400 + 16 * k + 10];
                if g != w {
                    failures.push(format!(
                        "{m:#018x}/{se:#06x} [{mname}] store {k}: want {w:02x?} got {g:02x?}"
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
