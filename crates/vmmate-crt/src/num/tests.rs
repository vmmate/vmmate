// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! Wine's Windows-verified tables (dlls/ucrtbase/tests/string.c `test_strtod`, `test_strtof`;
//! dlls/msvcrt/tests/string.c `test__strtod`, `test_strtol`) and the grammar's edges.

#![allow(
    clippy::excessive_precision,
    reason = "Wine's test literals, as written"
)]

use super::*;

fn ucrt(s: &str) -> Parsed<f64> {
    let z = format!("{s}\0");
    // SAFETY: a NUL-terminated string.
    unsafe { strtod(z.as_ptr(), b'.', true, || true) }.unwrap()
}

fn msv(s: &str) -> Parsed<f64> {
    let z = format!("{s}\0");
    // SAFETY: a NUL-terminated string.
    unsafe { strtod(z.as_ptr(), b'.', false, || true) }.unwrap()
}

fn wide(s: &str, ucrt: bool) -> Option<Parsed<f64>> {
    let z: Vec<u16> = s.encode_utf16().chain([0]).collect();
    // SAFETY: a NUL-terminated string.
    unsafe { strtod(z.as_ptr(), b'.', ucrt, || true) }
}

#[test]
fn ucrtbase_strtod_table() {
    let inf = f64::INFINITY;
    let rows: &[(&str, f64, usize, i32)] = &[
        ("infinity", inf, 8, 0),
        ("INFINITY", inf, 8, 0),
        ("InFiNiTy", inf, 8, 0),
        ("INF", inf, 3, 0),
        ("-inf", -inf, 4, 0),
        ("inf42", inf, 3, 0),
        ("inffoo", inf, 3, 0),
        ("infini", inf, 3, 0),
        ("input", 0.0, 0, 0),
        ("-input", 0.0, 0, 0),
        ("1.7976931348623159e+308", inf, 23, ERANGE),
        ("-1.7976931348623159e+308", -inf, 24, ERANGE),
        ("0x42", 66.0, 4, 0),
        ("0X42", 66.0, 4, 0),
        ("-0x42", -66.0, 5, 0),
        ("0x1p1", 2.0, 5, 0),
        ("0x1P1", 2.0, 5, 0),
        ("0x1p+1", 2.0, 6, 0),
        ("0x2p-1", 1.0, 6, 0),
        ("0xA", 10.0, 3, 0),
        ("0xa", 10.0, 3, 0),
        ("0xABCDEF", 11259375.0, 8, 0),
        ("0Xabcdef", 11259375.0, 8, 0),
        ("0x1.1", 1.0625, 5, 0),
        ("0x1.1p1", 2.125, 7, 0),
        ("0x1.A", 1.625, 5, 0),
        ("0x1p1a", 2.0, 5, 0),
        ("0xp3", 0.0, 1, 0),
        ("0x.", 0.0, 1, 0),
        ("0x.8", 0.5, 4, 0),
        ("0x.8p", 0.5, 4, 0),
        ("0x0p10000000000000000000000000", 0.0, 30, 0),
        ("0x1p-1026", 1.3906711615670009e-309, 9, 0),
        (
            "0x1ffffffffffffe.80000000000000000000",
            9007199254740990.0,
            37,
            0,
        ),
        (
            "0x1ffffffffffffe.80000000000000000001",
            9007199254740991.0,
            37,
            0,
        ),
        (
            "0x1fffffffffffff.80000000000000000000",
            9007199254740992.0,
            37,
            0,
        ),
        (
            "0x1fffffffffffff.80000000000000000001",
            9007199254740992.0,
            37,
            0,
        ),
        (
            "4.0621786324484881721115322e-53",
            4.0621786324484881721115322e-53,
            31,
            0,
        ),
        (
            "1.8905590910042396899370942",
            1.8905590910042396899370942,
            27,
            0,
        ),
        ("1.7976931348623158e+308", 1.7976931348623158e+308, 23, 0),
        ("2.2250738585072014e-308", 2.2250738585072014e-308, 23, 0),
        ("4.9406564584124654e-324", 4.9406564584124654e-324, 23, 0),
        ("2.48e-324", 4.9406564584124654e-324, 9, 0),
        ("2.47e-324", 0.0, 9, ERANGE),
    ];
    for &(s, v, len, err) in rows {
        let p = ucrt(s);
        assert_eq!(
            (p.value.to_bits(), p.end, p.err),
            (v.to_bits(), len, err),
            "{s}"
        );
    }
    for s in ["NAN", "nan", "NaN"] {
        let p = ucrt(s);
        assert!(p.value.is_nan() && p.end == 3 && p.err == 0, "{s}");
    }
    assert_eq!(ucrt("-nan").value.to_bits(), u64::MAX);
    assert_eq!(ucrt("nan").value.to_bits(), u64::MAX >> 1);
}

#[test]
fn ucrtbase_strtof_table() {
    let rows: &[(&str, usize, f32, i32)] = &[
        ("12.1", 4, 12.1, 0),
        ("-13.721", 7, -13.721, 0),
        ("1.e40", 5, f32::INFINITY, ERANGE),
        ("-1.e40", 6, f32::NEG_INFINITY, ERANGE),
        ("0.0", 3, 0.0, 0),
        ("1.4e-45", 7, 1.4e-45, 0),
        ("-1.4e-45", 8, -1.4e-45, 0),
        ("1.e-60", 6, 0.0, ERANGE),
        ("-1.e-60", 7, -0.0, ERANGE),
    ];
    for &(s, len, v, err) in rows {
        let z = format!("{s}\0");
        // SAFETY: a NUL-terminated string.
        let p = unsafe { strtof(z.as_ptr(), b'.', || true) }.unwrap();
        assert_eq!(
            (p.value.to_bits(), p.end, p.err),
            (v.to_bits(), len, err),
            "{s}"
        );
    }
}

#[test]
fn grammar_edges() {
    // msvcrt.dll: no infinity, nan or hexadecimal; both take a d/D exponent
    assert_eq!((msv("inf").value, msv("inf").end), (0.0, 0));
    assert_eq!((msv("0x42").value, msv("0x42").end), (0.0, 1));
    assert_eq!((msv("1d5").value, msv("1d5").end), (1e5, 3));
    assert_eq!((ucrt("1D-2").value, ucrt("1D-2").end), (0.01, 4));
    // an exponent without digits is left alone; so is its sign
    assert_eq!(ucrt("1e").end, 1);
    assert_eq!(ucrt("1e+").end, 1);
    assert_eq!(ucrt("1e-x").end, 1);
    assert_eq!(ucrt("  \t-.5x").end, 6);
    assert_eq!(ucrt("  \t-.5x").value, -0.5);
    assert_eq!(ucrt(" .").end, 0);
    assert_eq!(ucrt("-").end, 0);
    assert_eq!(ucrt("+.e1").end, 0);
    assert_eq!(ucrt("-0").value.to_bits(), (-0.0f64).to_bits());
    assert_eq!(ucrt("000.000e99999999999").value, 0.0);
    assert_eq!(
        ucrt("1e99999999999"),
        Parsed {
            value: f64::INFINITY,
            end: 13,
            err: ERANGE
        }
    );
    assert_eq!(ucrt("1e-99999999999").err, ERANGE);
    assert_eq!(ucrt("0.000001234").value, 0.000001234);
    assert_eq!(
        ucrt("123456789012345678901234567890").value,
        123456789012345678901234567890.0
    );
    // the halfway cases and a long tail
    assert_eq!(ucrt("9007199254740993").value, 9007199254740992.0);
    assert_eq!(
        ucrt("9007199254740993.0000000000000000000000001").value,
        9007199254740994.0
    );
    let long = format!("1.{}1e0", "0".repeat(2000));
    assert_eq!(ucrt(&long).value, 1.0);
    let long = format!("0.{}e1", "9".repeat(2000));
    assert_eq!(ucrt(&long).value, 10.0);
    // another decimal point
    let z = b"1,5\0";
    // SAFETY: a NUL-terminated string.
    let p = unsafe { strtod(z.as_ptr(), b',', true, || true) }.unwrap();
    assert_eq!((p.value, p.end), (1.5, 3));
    // narrow 0xff widens to WEOF
    let z = b"1.5\xff\0";
    // SAFETY: a NUL-terminated string.
    let p = unsafe { strtod(z.as_ptr(), b'.', true, || true) }.unwrap();
    assert_eq!((p.value, p.end), (1.5, 4));
    // white space outside ASCII is the locale's
    let z = b"\xa01\0";
    // SAFETY: a NUL-terminated string.
    assert!(unsafe { strtod(z.as_ptr(), b'.', true, || false) }.is_none());
    // SAFETY: as above.
    let p = unsafe { strtod(z.as_ptr(), b'.', true, || true) }.unwrap();
    assert_eq!(p.end, 0);
    assert!(wide("\u{3000}1", true).is_none());
    assert_eq!(wide(" 2.5e1", true).unwrap().value, 25.0);
    assert_eq!(wide("0x10", false).unwrap().end, 1);
}

fn i64s(s: &str, base: u32) -> (i64, usize, i32) {
    let z = format!("{s}\0");
    // SAFETY: a NUL-terminated string.
    let p = unsafe { strtoi(z.as_ptr(), base, true, || true) }.unwrap();
    (p.value as i64, p.end, p.err)
}

fn u64s(s: &str, base: u32) -> (u64, usize, i32) {
    let z = format!("{s}\0");
    // SAFETY: a NUL-terminated string.
    let p = unsafe { strtoi(z.as_ptr(), base, false, || true) }.unwrap();
    (p.value, p.end, p.err)
}

#[test]
fn strtol_family() {
    assert_eq!(i64s("-1234", 0), (-1234, 5, 0));
    assert_eq!(i64s(" 0x1F", 0), (31, 5, 0));
    assert_eq!(i64s("0X1f", 16), (31, 4, 0));
    assert_eq!(i64s("0x", 16), (0, 0, 0));
    assert_eq!(i64s("0x", 0), (0, 0, 0));
    assert_eq!(i64s("017", 0), (15, 3, 0));
    assert_eq!(i64s("08", 0), (0, 1, 0));
    assert_eq!(i64s("zZ", 36), (35 * 36 + 35, 2, 0));
    assert_eq!(i64s("9223372036854775807", 10), (i64::MAX, 19, 0));
    assert_eq!(i64s("9223372036854775808", 10), (i64::MAX, 19, ERANGE));
    assert_eq!(i64s("-9223372036854775808", 10), (i64::MIN, 20, 0));
    assert_eq!(i64s("-9223372036854775809x", 10), (i64::MIN, 20, ERANGE));
    assert_eq!(i64s("+", 10), (0, 0, 0));
    assert_eq!(u64s("-1", 10), (u64::MAX, 2, 0));
    assert_eq!(u64s("18446744073709551616", 10), (u64::MAX, 20, ERANGE));
    assert_eq!(u64s("-18446744073709551616", 10), (1, 21, ERANGE));
    // msvcrt test_strtol: strtoul("-4294967296") is 1 with ERANGE, strtol clamps
    let l = |s: &str, unsigned: bool| {
        let z = format!("{s}\0");
        // SAFETY: a NUL-terminated string.
        clamp_long(
            unsafe { strtoi(z.as_ptr(), 10, true, || true) }.unwrap(),
            unsigned,
        )
    };
    assert_eq!(
        (l("-4294967296", true).value, l("-4294967296", true).err),
        (1, ERANGE)
    );
    assert_eq!(
        (l("-4294967295", true).value, l("-4294967295", true).err),
        (1, 0)
    );
    assert_eq!(
        (l("4294967295", true).value, l("4294967295", true).err),
        (u32::MAX, 0)
    );
    assert_eq!(
        (l("4294967296", true).value, l("4294967296", true).err),
        (u32::MAX, ERANGE)
    );
    assert_eq!(l("-2147483649", false).value as i32, i32::MIN);
    assert_eq!(l("-2147483649", false).err, ERANGE);
    assert_eq!(l("2147483647", false).value as i32, i32::MAX);
    // the locale's case mapping and digits outside ASCII
    let z = b"1I\0";
    // SAFETY: NUL-terminated strings.
    unsafe {
        assert!(strtoi(z.as_ptr(), 36, true, || false).is_none());
        assert_eq!(
            strtoi(z.as_ptr(), 36, true, || true).unwrap().value,
            36 + 18
        );
        assert_eq!(strtoi(z.as_ptr(), 10, true, || true).unwrap().end, 1);
    }
    let w: Vec<u16> = "12\u{ff13}\0".encode_utf16().collect();
    // SAFETY: a NUL-terminated string.
    assert!(unsafe { strtoi(w.as_ptr(), 10, true, || true) }.is_none());
    let w: Vec<u16> = "-0X7fz\0".encode_utf16().collect();
    // SAFETY: a NUL-terminated string.
    let p = unsafe { strtoi(w.as_ptr(), 0, true, || true) }.unwrap();
    assert_eq!((p.value as i64, p.end), (-127, 5));
}

#[test]
fn msvcrt_atoi() {
    let a = |s: &str| {
        let z = format!("{s}\0");
        // SAFETY: a NUL-terminated string.
        unsafe { atoi_wrapping(z.as_ptr(), || true, false) }.unwrap() as u32 as i32
    };
    assert_eq!(a(" -42x"), -42);
    assert_eq!(a("+7"), 7);
    assert_eq!(a("4294967297"), 1);
    assert_eq!(a("x1"), 0);
}

#[test]
fn wtoi64_wraps() {
    let w: Vec<u16> = " -123456789012345678901\0".encode_utf16().collect();
    // SAFETY: a NUL-terminated string.
    let v = unsafe { atoi_wrapping(w.as_ptr(), || true, true) }.unwrap();
    assert_eq!(v, 123456789012345678901u128.wrapping_neg() as u64);
}
