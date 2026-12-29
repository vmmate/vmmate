// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! Floating-point conversions: the MS oracle, exact digits, flags and the faces'
//! float state.

use super::super::*;
use super::{no_report, oracle, safe_env};

/// A float source: "." and msvcrt.dll's default three-digit exponents.
fn dot() -> Option<FloatInfo> {
    Some(FloatInfo {
        decimal_point: b'.',
        three_digit_exp: true,
    })
}

fn ffmt(o: u64, f: &str, a: &[u64]) -> (Option<i32>, String) {
    let mut buf = vec![0x55u8; 1200];
    let f = format!("{f}\0");
    // SAFETY: a NUL-terminated format, 8-byte argument slots, a 1200-byte buffer.
    let r = unsafe {
        common_vsprintf(
            o,
            buf.as_mut_ptr(),
            buf.len(),
            f.as_ptr(),
            va(f.bytes().map(u32::from), a).as_ptr().cast(),
            &no_report,
            &dot,
        )
    };
    let n = buf.iter().position(|&b| b == 0).unwrap_or(0);
    (r, String::from_utf8_lossy(&buf[..n]).into_owned())
}

fn wffmt(o: u64, f: &str, a: &[u64]) -> (Option<i32>, String) {
    let mut buf = vec![0x5555u16; 1200];
    let f: Vec<u16> = f.encode_utf16().chain([0]).collect();
    // SAFETY: as ffmt.
    let r = unsafe {
        common_vsprintf(
            o,
            buf.as_mut_ptr(),
            buf.len(),
            f.as_ptr(),
            va(f.iter().map(|&c| u32::from(c)), a).as_ptr().cast(),
            &no_report,
            &dot,
        )
    };
    let n = buf.iter().position(|&b| b == 0).unwrap_or(0);
    (r, String::from_utf16_lossy(&buf[..n]))
}

fn mfmt(f: &str, a: &[u64], fl: FloatSrc<'_>) -> (Option<i32>, String) {
    let mut buf = vec![0x55u8; 1200];
    let f = format!("{f}\0");
    // SAFETY: as ffmt.
    let r = unsafe {
        msvcrt_vsnprintf(
            buf.as_mut_ptr(),
            buf.len(),
            f.as_ptr(),
            va(f.bytes().map(u32::from), a).as_ptr().cast(),
            fl,
        )
    };
    let n = buf.iter().position(|&b| b == 0).unwrap_or(0);
    (r, String::from_utf8_lossy(&buf[..n]).into_owned())
}

fn d(v: f64) -> u64 {
    v.to_bits()
}

/// Windows' answers (Wine's Windows-verified tables): every ucrtbase option set, narrow and
/// wide, and msvcrt.dll's (17 significant digits where Wine has a todo).
#[test]
fn oracle_tables() {
    let mut n = 0;
    for &(o, f, v, want) in oracle::UCRT {
        let w = (Some(want.len() as i32), want.to_string());
        assert_eq!(ffmt(o, f, &[d(v)]), w, "ucrt {o:#x} {f} {v:e}");
        assert_eq!(wffmt(o | 4, f, &[d(v)]), w, "ucrt wide {o:#x} {f} {v:e}");
        n += 1;
    }
    for &(f, v, want, _wine_differs) in oracle::MSVCRT {
        let w = (Some(want.len() as i32), want.to_string());
        assert_eq!(mfmt(f, &[d(v)], &dot), w, "msvcrt {f} {v:e}");
        n += 1;
    }
    assert!(n > 800, "{n}");
    // ucrtbase test_printf_legacy_msvcrt / _three_digit_exp
    let (inf, ninf, nan, ind) = (
        d(f64::INFINITY),
        d(f64::NEG_INFINITY),
        0x7ff8_0000_0000_0000u64,
        0xfff8_0000_0000_0000u64,
    );
    let cases: &[(u64, &str, &[u64], &str)] = &[
        (0, "%F", &[d(1.23)], "1.230000"),
        (
            0,
            "%f %F %f %e %E %g %G",
            &[inf, inf, ninf, inf, inf, inf, inf],
            "inf INF -inf inf INF inf INF",
        ),
        (8, "%f", &[inf], "1.#INF00"),
        (0, "%f %F", &[nan, nan], "nan NAN"),
        (8, "%f", &[nan], "1.#QNAN0"),
        (0, "%f %F", &[ind, ind], "-nan(ind) -NAN(IND)"),
        (8, "%f", &[ind], "-1.#IND00"),
        (0, "%E", &[d(1.23)], "1.230000E+00"),
        (0x10, "%E", &[d(1.23)], "1.230000E+000"),
        (0, "%E", &[d(1.23e123)], "1.230000E+123"),
    ];
    for &(o, f, a, want) in cases {
        assert_eq!(ffmt(o, f, a).1, want, "{f}");
    }
}

/// Exact digits (no approximation): Rust's own exact formatter (round-half-even on the exact
/// value, as the UCRT's STANDARD_ROUNDING) over the extremes and long precisions.
#[test]
fn exact_digits() {
    let vals = [
        0.1,
        2.0f64.powi(-1074),
        f64::MIN_POSITIVE,
        f64::MAX,
        1e23,
        123_456_789.123_456_79,
        0.3,
        2.5e-310,
        f64::from_bits(0x44b5_2d02_c7e1_4af6),
        1.0 / 3.0,
        0.0,
    ];
    for &v in &vals {
        for p in [0usize, 1, 5, 17, 25, 60, 400, 800] {
            let want = format!("{v:.p$}");
            let got = ffmt(0x20, &format!("%.{p}f"), &[d(v)]).1;
            assert_eq!(got, want, "%.{p}f {v:e}");
            let want = format!("{v:.p$e}");
            let (m, e) = want.split_once('e').unwrap();
            let e: i32 = e.parse().unwrap();
            // the CRT writes at least two exponent digits and a sign
            let want = format!("{m}e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs());
            let got = ffmt(0x20, &format!("%.{p}e"), &[d(v)]).1;
            assert_eq!(got, want, "%.{p}e {v:e}");
        }
    }
    // ties: half-up by default, half-even with STANDARD_ROUNDING
    for (v, p, up, even) in [
        (0.5, 0, "1", "0"),
        (1.5, 0, "2", "2"),
        (2.5, 0, "3", "2"),
        (0.125, 2, "0.13", "0.12"),
    ] {
        let f = format!("%.{p}f");
        assert_eq!(ffmt(0, &f, &[d(v)]).1, up);
        assert_eq!(ffmt(0x20, &f, &[d(v)]).1, even);
    }
    // a carry into a new digit; %g switching to %e after it
    assert_eq!(
        ffmt(
            0,
            "%.2f|%.0e|%g|%.3g",
            &[d(9.996), d(9.5), d(999_999.5), d(999.9)]
        )
        .1,
        "10.00|1e+01|1e+06|1e+03"
    );
    // msvcrt.dll: 17 significant digits, then zeros, in the integer part too
    assert_eq!(mfmt("%.0f", &[d(1e23)], &dot).1, "99999999999999992000000");
    assert_eq!(
        mfmt("%.20e", &[d(0.1)], &dot).1,
        "1.00000000000000010000e-001"
    );
    assert_eq!(ffmt(0, "%.0f", &[d(1e23)]).1, "99999999999999991611392");
    // fuzz finding: the cap's rounding must leave %g's trimming intact
    for (f, v, want) in [
        ("%.20g", -1.0, "-1"),
        ("%.24G", 1.0, "1"),
        ("%#.20g", 1.0, "1.0000000000000000000"),
        ("%.21g", 1e-4, "0.0001"),
        ("%.20g", 0.1, "0.10000000000000001"),
        ("%.25g", 1e23, "99999999999999992000000"),
        ("%.18f", core::f64::consts::E, "2.718281828459045100"),
    ] {
        assert_eq!(mfmt(f, &[d(v)], &dot).1, want, "{f} {v:e}");
    }
}

/// Flags, widths and the decimal point; a negative `.*` precision is omitted; the msvcrt
/// output format; the decline without float state; the legacy buffer filling then failing.
#[test]
fn flags_and_env() {
    assert_eq!(
        ffmt(
            0,
            "[%+08.2f|%-8.1e|% g|%#g|%#.0f|%010.3a]",
            &[d(-3.25159), d(2.5), d(1e-5), d(1.0), d(3.0), d(1.0)]
        )
        .1,
        "[-0003.25|2.5e+00 | 1e-05|1.00000|3.|0x1.000p+0]"
    );
    assert_eq!(
        ffmt(
            0,
            "%.*f|%.*e",
            &[(-3i64) as u64, d(0.5), (-1i64) as u64, d(0.5)]
        )
        .1,
        "0.500000|5.000000e-01"
    );
    let comma = || {
        Some(FloatInfo {
            decimal_point: b',',
            three_digit_exp: false,
        })
    };
    assert_eq!(
        mfmt("%.2f %e %g", &[d(1.5), d(1.5), d(0.25)], &comma).1,
        "1,50 1,500000e+00 0,25"
    );
    assert_eq!(mfmt("%e", &[d(1.5)], &dot).1, "1.500000e+000");
    assert_eq!(mfmt("%e", &[d(1.5)], &no_float).0, None);
    let mut b = [0u8; 6];
    // SAFETY: a 6-byte buffer.
    let r = unsafe {
        msvcrt_vsnprintf(
            b.as_mut_ptr(),
            6,
            c"%f".as_ptr().cast(),
            va("%f".bytes().map(u32::from), &[d(3.25)]).as_ptr().cast(),
            &dot,
        )
    };
    assert_eq!((r, &b), (Some(-1), b"3.2500"));
    // sprintf_s serves floats itself now
    let e = safe_env(false, None);
    let mut b = [b'#'; 8];
    let rep = |x: i32| e.reports.borrow_mut().push(x);
    let env = SafeEnv {
        report: &rep,
        errno: &|_| panic!("errno"),
        count_output: &|| false,
        wine_c99: &|_, _| panic!("wine"),
        float: &dot,
    };
    // SAFETY: an 8-byte buffer.
    unsafe {
        let a = [d(2.5)];
        let r = common_vsprintf_s(
            0,
            b.as_mut_ptr(),
            8,
            c"%.2f".as_ptr().cast(),
            va("%.2f".bytes().map(u32::from), &a).as_ptr().cast(),
            &env,
        );
        assert_eq!((r, &b[..5]), (Some(4), &b"2.50\0"[..]));
        let r = common_vsprintf_s(
            0,
            b.as_mut_ptr(),
            4,
            c"%.2f".as_ptr().cast(),
            va("%.2f".bytes().map(u32::from), &a).as_ptr().cast(),
            &env,
        );
        assert_eq!((r, b[0]), (Some(-1), 0));
    }
    assert_eq!(*e.reports.borrow(), [ERANGE]);
}

/// Fuzz finding: `%g` with a precision near INT_MAX walked every zero limb below
/// the number (seconds per call, as Wine's pf_output_fp). Past the last significant digit `%g`
/// trims, so any such precision prints what a precision of 800 prints, now in bounded time.
#[test]
fn huge_g_precision_is_bounded() {
    let t = std::time::Instant::now();
    for v in [
        0.0,
        1.0,
        0.1,
        1.0 / 3.0,
        1e-300,
        4.9e-324,
        1.7976931348623157e308,
        -2.5e-7,
        123456.789,
    ] {
        for g in ["g", "G"] {
            let want = ffmt(0, &format!("%.800{g}"), &[d(v)]);
            for p in [2_147_483_000, i32::MAX - 4096, 100_000_000] {
                assert_eq!(
                    ffmt(0, &format!("%.{p}{g}"), &[d(v)]),
                    want,
                    "{v:e} %.{p}{g}"
                );
            }
        }
    }
    assert!(t.elapsed().as_secs() < 5, "{:?}", t.elapsed());
}
