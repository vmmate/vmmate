// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! crate::vcrt's unit tests: each row of crt-complete.md §7.2 on the cores it changes.

use super::Ver;
use crate::fmt::{Dialect, FloatInfo, legacy_vsnprintf, va};
use crate::time::{self, C_TIME, MAX_TIME64, Tm};

#[test]
fn versions_from_module_names() {
    assert_eq!(Ver::of("msvcrt"), Ver::MSVCRT);
    assert_eq!(Ver::of("msvcr100"), Ver::MSVCR100);
    assert_eq!(Ver::of("msvcr110"), Ver::MSVCR110);
    assert_eq!(Ver::of("msvcr120"), Ver::MSVCR120);
    assert_eq!(Ver::of("ucrtbase"), Ver::UCRT);
    assert_eq!(Ver::of("vcruntime140"), Ver::UCRT);
    assert_eq!(Ver::of("version"), Ver::MSVCRT);
    assert_eq!(Ver::of_ucrt(true), Ver::UCRT);
    assert_eq!(Ver::of_ucrt(false), Ver::MSVCRT);
    const _: () = assert!(Ver::of("msvcr120").0 == 120);
}

/// crt-complete.md §7.2, row by row: (msvcrt, msvcr100, msvcr110, msvcr120, ucrtbase).
#[test]
fn version_table() {
    let all = [
        Ver::MSVCRT,
        Ver::MSVCR100,
        Ver::MSVCR110,
        Ver::MSVCR120,
        Ver::UCRT,
    ];
    let row = |f: fn(Ver) -> bool| all.map(f);
    let x86 = cfg!(target_arch = "x86");
    assert_eq!(row(Ver::strncmp_sign), [!x86, !x86, true, true, true]);
    assert_eq!(
        row(Ver::strtod_clears_errno),
        [true, false, false, false, false]
    );
    assert_eq!(row(Ver::own_atoi), [true, false, false, false, false]);
    assert_eq!(
        row(Ver::printf_c99_sizes),
        [true, false, false, false, true]
    );
    assert_eq!(row(Ver::strftime_wide), [false, true, true, true, true]);
    assert_eq!(row(Ver::c99_math), [false, false, false, true, true]);
    assert_eq!(row(Ver::ucrt), [false, false, false, false, true]);
    assert_eq!(
        all.map(Ver::gmtime64_range),
        [
            (0, MAX_TIME64),
            (-43_200, MAX_TIME64 + 46_800),
            (-43_200, MAX_TIME64 + 46_800),
            (-43_200, MAX_TIME64 + 46_800),
            (-43_200, MAX_TIME64 + 1_605_600),
        ]
    );
    assert!(Dialect::legacy(Ver::MSVCRT) == Dialect::Msvcrt);
    for v in [Ver::MSVCR100, Ver::MSVCR110, Ver::MSVCR120] {
        assert!(Dialect::legacy(v) == Dialect::Msvcr);
    }
}

#[test]
fn switch_values() {
    assert!(super::switch_value(Some("1")) && super::switch_value(Some("2")));
    for v in [None, Some(""), Some("0"), Some("3"), Some("yes")] {
        assert!(!super::switch_value(v), "{v:?}");
    }
}

#[test]
fn msvcr_gmtime_range() {
    let at = |t: i64| {
        time::gmtime64_v(t, Ver::MSVCR120).map(|g| (g.tm_year, g.tm_hour, g.tm_min, g.tm_sec))
    };
    assert_eq!(at(-43_200), Some((69, 12, 0, 0)));
    assert_eq!(at(-43_201), None);
    assert_eq!(at(MAX_TIME64 + 46_800), Some((1101, 20, 59, 59)));
    assert_eq!(at(MAX_TIME64 + 46_801), None);
    assert_eq!(time::gmtime64_v(0, Ver::MSVCR100), time::gmtime64(0, false));
}

fn printf(d: Dialect, f: &str, a: &[u64]) -> (Option<i32>, String) {
    let mut buf = vec![0x55u8; 64];
    let f = format!("{f}\0");
    let fi = || {
        Some(FloatInfo {
            decimal_point: b'.',
            three_digit_exp: true,
        })
    };
    // SAFETY: a NUL-terminated format, the target's va_list, a 64-byte buffer.
    let r = unsafe {
        legacy_vsnprintf(
            buf.as_mut_ptr(),
            buf.len(),
            f.as_ptr(),
            va(f.bytes().map(u32::from), a).as_ptr().cast(),
            d,
            &fi,
        )
    };
    let n = buf.iter().position(|&b| b == 0).unwrap_or(0);
    (r, String::from_utf8_lossy(&buf[..n]).into_owned())
}

/// printf.h:1119: msvcr80..120 stop the size loop at `z`, `t` and `j`, so the conversion is the
/// invalid `z`: Wine `continue`s without stepping past it, so `zd` is text and no argument is taken.
#[test]
fn msvcr_printf_has_no_c99_sizes() {
    assert_eq!(
        printf(Dialect::Msvcrt, "%zd|%td|%jd", &[5, 6, 7]),
        (Some(5), "5|6|7".into())
    );
    assert_eq!(
        printf(Dialect::Msvcr, "%zd|%td|%jd", &[5, 6, 7]),
        (Some(8), "zd|td|jd".into())
    );
    assert_eq!(
        printf(Dialect::Msvcr, "%I64d %Id %hd %ld", &[5, 6, 7, 8]),
        (Some(7), "5 6 7 8".into())
    );
    // the legacy float rules are msvcrt.dll's: 17 significant digits, then zeros
    let third = (1.0f64 / 3.0).to_bits();
    let want = printf(Dialect::Msvcrt, "%.20f", &[third]);
    assert_eq!(printf(Dialect::Msvcr, "%.20f", &[third]), want);
    assert_eq!(want.1, "0.33333333333333331000");
}

fn strftime<C: crate::fmt::Unit>(
    max: usize,
    f: &str,
    v: Ver,
) -> (Option<time::StrftimeResult>, Vec<u32>) {
    let mut b = vec![C::trunc(0xaaaa); max];
    let fw: Vec<C> = f.bytes().map(C::of).collect();
    let t = Tm {
        tm_sec: 5,
        tm_min: 4,
        tm_hour: 3,
        tm_mday: 2,
        tm_mon: 0,
        tm_year: 99,
        tm_wday: 6,
        tm_yday: 1,
        tm_isdst: 0,
    };
    // SAFETY: a buffer of max units.
    let r = unsafe { time::strftime_with_v(b.as_mut_ptr(), max, &fw, &t, &C_TIME, v) };
    (r, b.iter().map(|u| u.code()).collect())
}

/// time.c:1469/1547: from msvcr100 on, strftime formats through a wide temporary (a failure leaves
/// only `out[0]` = 0) and wcsftime formats wide (no `4 * max` narrow pass); the conversions stay
/// msvcrt.dll's (`%D` is the UCRT's alone).
#[test]
fn msvcr_strftime_paths() {
    let (r, b) = strftime::<u8>(4, "%Y-%m", Ver::MSVCRT);
    assert_eq!(r.map(|r| (r.ret, r.errno)), Some((0, time::ERANGE)));
    assert_eq!(
        &b[..4],
        &[0, u32::from(b'9'), u32::from(b'9'), u32::from(b'9')]
    );
    let (r, b) = strftime::<u8>(4, "%Y-%m", Ver::MSVCR120);
    assert_eq!(r.map(|r| (r.ret, r.errno)), Some((0, time::ERANGE)));
    assert_eq!(&b[..4], &[0, 0xaa, 0xaa, 0xaa]);
    let (r, b) = strftime::<u16>(8, "%H:%M", Ver::MSVCR100);
    assert_eq!(r.map(|r| (r.ret, r.errno)), Some((5, 0)));
    assert_eq!(
        &b[..6],
        &"03:04"
            .bytes()
            .map(u32::from)
            .chain([0])
            .collect::<Vec<_>>()[..]
    );
    assert_eq!(strftime::<u8>(16, "%D", Ver::MSVCR120).0, None);
    assert_eq!(
        strftime::<u8>(16, "%D", Ver::UCRT).0.map(|r| r.ret),
        Some(8)
    );
    // %y needs a year from 1900 before the UCRT (time.c:1391)
    assert_eq!(
        strftime::<u8>(16, "%y", Ver::MSVCR110).0.map(|r| r.ret),
        Some(2)
    );
}

/// msvcr120's `_strtof_l`: the UCRT's float conversion over the grammar without infinity, nan
/// and hexadecimal (string.c:599, 768).
#[test]
fn msvcr120_strtof_grammar() {
    let parse = |s: &[u8], ucrt: bool| {
        let s: Vec<u8> = s.iter().copied().chain([0]).collect();
        // SAFETY: a NUL-terminated string.
        unsafe { crate::num::strtof_with(s.as_ptr(), b'.', ucrt, || true) }
            .map(|p| (p.value, p.end, p.err))
    };
    assert_eq!(parse(b"inf", true), Some((f32::INFINITY, 3, 0)));
    assert_eq!(parse(b"inf", false), Some((0.0, 0, 0)));
    assert_eq!(parse(b"0x10", false), Some((0.0, 1, 0)));
    assert_eq!(parse(b"1e39", false).map(|p| p.2), Some(crate::num::ERANGE));
    assert_eq!(parse(b"1.5", false), Some((1.5, 3, 0)));
}
