// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! Wine's own test tables (dlls/ucrtbase/tests/misc.c `test_strftime` / `test_gmtime64`,
//! dlls/msvcrt/tests/time.c `test_strftime` / `test_gmtime`, Wine 11.0): their `ok()` lines are
//! the answers. An expected "" with the invalid-parameter handler is a decline here.

#![allow(clippy::unwrap_used, reason = "tests")]

use super::*;

fn tm(v: [i32; 9]) -> Tm {
    Tm {
        tm_sec: v[0],
        tm_min: v[1],
        tm_hour: v[2],
        tm_mday: v[3],
        tm_mon: v[4],
        tm_year: v[5],
        tm_wday: v[6],
        tm_yday: v[7],
        tm_isdst: v[8],
    }
}

/// One call with a buffer of `max` units prefilled with 0xaa: the text (None: declined, with the
/// buffer untouched; "<ERANGE>" for ERANGE) and the buffer as bytes.
fn call<C: Unit>(
    max: usize,
    f: &str,
    t: &Tm,
    td: &TimeData<'_>,
    ucrt: bool,
) -> (Option<String>, Vec<u8>) {
    let mut b = vec![C::trunc(0xaaaa); max];
    let fw: Vec<C> = f.bytes().map(C::of).collect();
    // SAFETY: a buffer of max units.
    let r = unsafe { strftime_with(b.as_mut_ptr(), max, &fw, t, td, ucrt) };
    let bytes: Vec<u8> = b.iter().map(|u| u.code() as u8).collect();
    let s = match r {
        None => {
            assert!(
                b.iter().all(|u| u.code() == C::trunc(0xaaaa).code()),
                "{f:?}: declined after writing"
            );
            None
        }
        Some(StrftimeResult {
            ret: 0,
            errno: ERANGE,
        }) => Some("<ERANGE>".into()),
        Some(StrftimeResult { ret, errno: 0 }) => {
            if ret < max {
                assert_eq!(bytes[ret], 0, "{f:?}");
            }
            Some(String::from_utf8(bytes[..ret].to_vec()).unwrap())
        }
        Some(r) => panic!("{f:?}: {r:?}"),
    };
    (s, bytes)
}

/// ucrtbase `strftime` and `wcsftime` (they must agree), 256 units.
fn ucrt(f: &str, t: &Tm) -> Option<String> {
    let n = call::<u8>(256, f, t, &C_TIME, true).0;
    assert_eq!(call::<u16>(256, f, t, &C_TIME, true).0, n, "wcsftime {f:?}");
    n
}

/// msvcrt `strftime` and `wcsftime` (they must agree), 256 units.
fn msvcrt(f: &str, t: &Tm) -> Option<String> {
    let n = call::<u8>(256, f, t, &C_TIME, false).0;
    assert_eq!(
        call::<u16>(256, f, t, &C_TIME, false).0,
        n,
        "wcsftime {f:?}"
    );
    n
}

const EPOCH: [i32; 9] = [0, 0, 0, 1, 0, 70, 4, 0, 0];

#[test]
fn ucrtbase_strftime_table() {
    let t: &[(&str, &str, [i32; 9])] = &[
        ("%C", "", [0, 0, 0, 1, 0, -2000, 4, 0, 0]),
        ("%C", "", [0, 0, 0, 1, 0, -1901, 4, 0, 0]),
        ("%C", "00", [0, 0, 0, 1, 0, -1900, 4, 0, 0]),
        ("%C", "18", [0, 0, 0, 1, 0, -1, 4, 0, 0]),
        ("%C", "19", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%C", "99", [0, 0, 0, 1, 0, 8099, 4, 0, 0]),
        ("%C", "", [0, 0, 0, 1, 0, 8100, 4, 0, 0]),
        ("%d", "", [0, 0, 0, 0, 0, 70, 4, 0, 0]),
        ("%d", "01", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%d", "31", [0, 0, 0, 31, 0, 70, 4, 0, 0]),
        ("%d", "", [0, 0, 0, 32, 0, 70, 4, 0, 0]),
        ("%D", "", [0, 0, 0, 1, 0, -1901, 4, 0, 0]),
        ("%D", "01/01/00", [0, 0, 0, 1, 0, -1900, 4, 0, 0]),
        ("%D", "01/01/99", [0, 0, 0, 1, 0, -1, 4, 0, 0]),
        ("%D", "01/01/70", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%D", "01/01/99", [0, 0, 0, 1, 0, 8099, 4, 0, 0]),
        ("%D", "", [0, 0, 0, 1, 0, 8100, 4, 0, 0]),
        ("%#D", "1/1/70", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%e", "", [0, 0, 0, 0, 0, 70, 4, 0, 0]),
        ("%e", " 1", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%e", "31", [0, 0, 0, 31, 0, 70, 4, 0, 0]),
        ("%e", "", [0, 0, 0, 32, 0, 70, 4, 0, 0]),
        ("%#e", "1", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%F", "1970-01-01", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%#F", "1970-1-1", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%R", "00:00", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%#R", "0:0", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%T", "00:00:00", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%#T", "0:0:0", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%u", "", [0, 0, 0, 1, 0, 117, -1, 0, 0]),
        ("%u", "7", [0, 0, 0, 1, 0, 117, 0, 0, 0]),
        ("%u", "1", [0, 0, 0, 1, 0, 117, 1, 0, 0]),
        ("%u", "6", [0, 0, 0, 1, 0, 117, 6, 0, 0]),
        ("%u", "", [0, 0, 0, 1, 0, 117, 7, 0, 0]),
        ("%h", "Jan", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%I", "", [0, 0, -1, 1, 0, 70, 4, 0, 0]),
        ("%I", "12", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%I", "01", [0, 0, 1, 1, 0, 70, 4, 0, 0]),
        ("%I", "11", [0, 0, 11, 1, 0, 70, 4, 0, 0]),
        ("%I", "12", [0, 0, 12, 1, 0, 70, 4, 0, 0]),
        ("%I", "01", [0, 0, 13, 1, 0, 70, 4, 0, 0]),
        ("%I", "11", [0, 0, 23, 1, 0, 70, 4, 0, 0]),
        ("%I", "", [0, 0, 24, 1, 0, 70, 4, 0, 0]),
        ("%n", "\n", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%r", "12:00:00 AM", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%r", "02:00:00 PM", [0, 0, 14, 1, 0, 121, 6, 0, 0]),
        ("%#r", "12:0:0 AM", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%#r", "2:0:0 PM", [0, 0, 14, 1, 0, 121, 6, 0, 0]),
        ("%t", "\t", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%g", "", [0, 0, 0, 1, 0, -1901, 4, 0, 0]),
        ("%g", "", [0, 0, 0, 1, 0, -1901, 3, 364, 0]),
        ("%g", "00", [0, 0, 0, 1, 0, -1900, 4, 0, 0]),
        ("%g", "70", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%g", "71", [0, 0, 0, 2, 0, 72, 0, 1, 0]),
        ("%g", "72", [0, 0, 0, 3, 0, 72, 1, 2, 0]),
        ("%g", "16", [0, 0, 0, 1, 0, 117, 0, 0, 0]),
        ("%g", "99", [0, 0, 0, 1, 0, 8099, 4, 0, 0]),
        ("%g", "00", [0, 0, 0, 1, 0, 8099, 3, 364, 0]),
        ("%g", "", [0, 0, 0, 1, 0, 8100, 0, 0, 0]),
        ("%g", "", [0, 0, 0, 1, 0, 8100, 4, 0, 0]),
        ("%G", "1970", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%G", "1971", [0, 0, 0, 2, 0, 72, 0, 1, 0]),
        ("%G", "1972", [0, 0, 0, 3, 0, 72, 1, 2, 0]),
        ("%G", "2016", [0, 0, 0, 1, 0, 117, 0, 0, 0]),
        ("%V", "01", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%V", "52", [0, 0, 0, 1, 0, 117, 0, 0, 0]),
        ("%V", "53", [0, 0, 14, 1, 0, 121, 6, 0, 0]),
        ("%y", "", [0, 0, 0, 0, 0, -1901, 0, 0, 0]),
        ("%y", "00", [0, 0, 0, 0, 0, -1900, 0, 0, 0]),
        ("%y", "99", [0, 0, 0, 0, 0, 8099, 0, 0, 0]),
        ("%y", "", [0, 0, 0, 0, 0, 8100, 0, 0, 0]),
        (
            "%c",
            "Thu Jan  1 00:00:00 1970",
            [0, 0, 0, 1, 0, 70, 4, 0, 0],
        ),
        (
            "%c",
            "Thu Feb 30 00:00:00 1970",
            [0, 0, 0, 30, 1, 70, 4, 0, 0],
        ),
        (
            "%#c",
            "Thursday, January 01, 1970 00:00:00",
            [0, 0, 0, 1, 0, 70, 4, 0, 0],
        ),
        (
            "%#c",
            "Thursday, February 30, 1970 00:00:00",
            [0, 0, 0, 30, 1, 70, 4, 0, 0],
        ),
        ("%x", "01/01/70", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%x", "02/30/70", [0, 0, 0, 30, 1, 70, 4, 0, 0]),
        (
            "%#x",
            "Thursday, January 01, 1970",
            [0, 0, 0, 1, 0, 70, 4, 0, 0],
        ),
        (
            "%#x",
            "Thursday, February 30, 1970",
            [0, 0, 0, 30, 1, 70, 4, 0, 0],
        ),
        ("%#x", "", [0, 0, 0, 30, 1, 70, 7, 0, 0]),
        ("%#x", "", [0, 0, 0, 30, 12, 70, 4, 0, 0]),
        ("%X", "00:00:00", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%X", "14:00:00", [0, 0, 14, 1, 0, 70, 4, 0, 0]),
        ("%X", "23:59:60", [60, 59, 23, 1, 0, 70, 4, 0, 0]),
    ];
    for (i, (f, want, v)) in t.iter().enumerate() {
        let got = ucrt(f, &tm(*v));
        let want = if want.is_empty() {
            None
        } else {
            Some(want.to_string())
        };
        assert_eq!(got, want, "{i}) {f:?}");
    }
    // the time zone is Wine's: declined
    assert_eq!(ucrt("%z", &tm(EPOCH)), None);
    assert_eq!(ucrt("%Z", &tm(EPOCH)), None);
}

#[test]
fn ucrtbase_iso_weeks() {
    let t: &[(i32, i32, [&str; 7])] = &[
        (
            100,
            0,
            [
                "99 52", "00 01", "00 01", "00 01", "00 01", "99 53", "99 52",
            ],
        ),
        (
            100,
            1,
            [
                "99 52", "00 01", "00 01", "00 01", "00 01", "00 01", "99 53",
            ],
        ),
        (
            100,
            2,
            [
                "99 53", "00 01", "00 01", "00 01", "00 01", "00 01", "00 01",
            ],
        ),
        (
            100,
            3,
            [
                "00 01", "00 01", "00 01", "00 01", "00 01", "00 01", "00 01",
            ],
        ),
        (
            100,
            4,
            [
                "00 01", "00 02", "00 01", "00 01", "00 01", "00 01", "00 01",
            ],
        ),
        (
            100,
            5,
            [
                "00 01", "00 02", "00 02", "00 01", "00 01", "00 01", "00 01",
            ],
        ),
        (
            100,
            6,
            [
                "00 01", "00 02", "00 02", "00 02", "00 01", "00 01", "00 01",
            ],
        ),
        (
            100,
            358,
            [
                "00 51", "00 52", "00 52", "00 52", "00 52", "00 52", "00 51",
            ],
        ),
        (
            100,
            359,
            [
                "00 51", "00 52", "00 52", "00 52", "00 52", "00 52", "00 52",
            ],
        ),
        (
            100,
            360,
            [
                "00 52", "00 52", "00 52", "00 52", "00 52", "00 52", "00 52",
            ],
        ),
        (
            100,
            361,
            [
                "00 52", "00 53", "00 52", "00 52", "00 52", "00 52", "00 52",
            ],
        ),
        (
            100,
            362,
            [
                "00 52", "00 53", "00 53", "00 52", "00 52", "00 52", "00 52",
            ],
        ),
        (
            100,
            363,
            [
                "00 52", "01 01", "00 53", "00 53", "00 52", "00 52", "00 52",
            ],
        ),
        (
            100,
            364,
            [
                "00 52", "01 01", "01 01", "00 53", "00 53", "00 52", "00 52",
            ],
        ),
        (
            100,
            365,
            [
                "00 52", "01 01", "01 01", "01 01", "00 53", "00 53", "00 52",
            ],
        ),
        (
            101,
            0,
            [
                "00 52", "01 01", "01 01", "01 01", "01 01", "00 53", "00 53",
            ],
        ),
        (
            101,
            1,
            [
                "00 53", "01 01", "01 01", "01 01", "01 01", "01 01", "00 53",
            ],
        ),
        (
            101,
            2,
            [
                "00 53", "01 01", "01 01", "01 01", "01 01", "01 01", "01 01",
            ],
        ),
        (
            101,
            3,
            [
                "01 01", "01 01", "01 01", "01 01", "01 01", "01 01", "01 01",
            ],
        ),
        (
            101,
            4,
            [
                "01 01", "01 02", "01 01", "01 01", "01 01", "01 01", "01 01",
            ],
        ),
        (
            101,
            5,
            [
                "01 01", "01 02", "01 02", "01 01", "01 01", "01 01", "01 01",
            ],
        ),
        (
            101,
            6,
            [
                "01 01", "01 02", "01 02", "01 02", "01 01", "01 01", "01 01",
            ],
        ),
        (
            101,
            358,
            [
                "01 51", "01 52", "01 52", "01 52", "01 52", "01 52", "01 51",
            ],
        ),
        (
            101,
            359,
            [
                "01 51", "01 52", "01 52", "01 52", "01 52", "01 52", "01 52",
            ],
        ),
        (
            101,
            360,
            [
                "01 52", "01 52", "01 52", "01 52", "01 52", "01 52", "01 52",
            ],
        ),
        (
            101,
            361,
            [
                "01 52", "01 53", "01 52", "01 52", "01 52", "01 52", "01 52",
            ],
        ),
        (
            101,
            362,
            [
                "01 52", "02 01", "01 53", "01 52", "01 52", "01 52", "01 52",
            ],
        ),
        (
            101,
            363,
            [
                "01 52", "02 01", "02 01", "01 53", "01 52", "01 52", "01 52",
            ],
        ),
        (
            101,
            364,
            [
                "01 52", "02 01", "02 01", "02 01", "01 53", "01 52", "01 52",
            ],
        ),
    ];
    for (year, yday, want) in t {
        for (wday, w) in want.iter().enumerate() {
            let t = tm([0, 0, 0, 1, 0, *year, wday as i32, *yday, 0]);
            assert_eq!(
                ucrt("%g %V", &t).as_deref(),
                Some(*w),
                "{year} {yday} {wday}"
            );
        }
    }
}

#[test]
fn msvcrt_strftime_table() {
    let epoch = tm(EPOCH);
    for f in [
        "%C", "%D", "%e", "%F", "%h", "%n", "%R", "%t", "%T", "%u", "%z", "%Z", "%", "%#", "%q",
    ] {
        assert_eq!(msvcrt(f, &epoch), None, "{f}");
    }
    assert_eq!(msvcrt("copy it", &epoch).as_deref(), Some("copy it"));
    assert_eq!(msvcrt("a%e", &epoch), None);
    let (r, b) = call::<u8>(2, "copy", &epoch, &C_TIME, false);
    assert_eq!(
        (r.as_deref(), b.as_slice()),
        (Some("<ERANGE>"), &[0, b'o'][..])
    );
    let t: &[(&str, &str, [i32; 9])] = &[
        ("e%#%e", "e%e", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%c", "01/01/70 00:00:00", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%c", "02/30/70 00:00:00", [0, 0, 0, 30, 1, 70, 4, 0, 0]),
        (
            "%#c",
            "Thursday, January 01, 1970 00:00:00",
            [0, 0, 0, 1, 0, 70, 4, 0, 0],
        ),
        (
            "%#c",
            "Thursday, February 30, 1970 00:00:00",
            [0, 0, 0, 30, 1, 70, 4, 0, 0],
        ),
        ("%x", "01/01/70", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%x", "02/30/70", [0, 0, 0, 30, 1, 70, 4, 0, 0]),
        (
            "%#x",
            "Thursday, January 01, 1970",
            [0, 0, 0, 1, 0, 70, 4, 0, 0],
        ),
        (
            "%#x",
            "Thursday, February 30, 1970",
            [0, 0, 0, 30, 1, 70, 4, 0, 0],
        ),
        ("%X", "00:00:00", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%X", "14:00:00", [0, 0, 14, 1, 0, 70, 4, 0, 0]),
        ("%a", "Thu", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%A", "Thursday", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%b", "Jan", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%B", "January", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%d", "01", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%#d", "1", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%H", "00", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%I", "12", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%j", "001", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%m", "01", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%#M", "0", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%p", "AM", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%U", "00", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%W", "00", [0, 0, 0, 1, 0, 70, 4, 0, 0]),
        ("%U", "01", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%W", "00", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%U", "53", [0, 0, 0, 1, 0, 70, 0, 365, 0]),
        ("%W", "52", [0, 0, 0, 1, 0, 70, 0, 365, 0]),
    ];
    for (i, (f, want, v)) in t.iter().enumerate() {
        assert_eq!(msvcrt(f, &tm(*v)).as_deref(), Some(*want), "{i}) {f:?}");
    }
    // msvcrt's %y wants a year from 1900, its pictures' yy a non-negative tm_year; 59 seconds
    assert_eq!(msvcrt("%y", &tm([0, 0, 0, 1, 0, -1, 4, 0, 0])), None);
    assert_eq!(msvcrt("%x", &tm([0, 0, 0, 1, 0, -1, 4, 0, 0])), None);
    assert_eq!(msvcrt("%S", &tm([60, 0, 0, 1, 0, 70, 4, 0, 0])), None);
    assert_eq!(msvcrt("%Y", &tm([0, 0, 0, 1, 0, 8100, 4, 0, 0])), None);
    assert_eq!(
        msvcrt("%y", &tm([0, 0, 0, 1, 0, 8100, 4, 0, 0])).as_deref(),
        Some("00")
    );
}

/// Wine's `_Strftime` tables with their own `__lc_time_data` (`strftime_format`'s pictures).
#[test]
fn pictures_with_time_data() {
    // (ucrt, format, expected, short_date, date, time)
    type Case = (
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        [i32; 9],
    );
    let t: &[Case] = &[
        ("%c", "x z", "x", "y", "z", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%#c", "y z", "x", "y", "z", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%X", "M1", "", "", "MMM", [0, 0, 1, 1, 0, 70, 0, 0, 0]),
        ("%X", "1", "", "", "h", [0, 0, 1, 1, 0, 70, 0, 0, 0]),
        ("%X", "01", "", "", "hh", [0, 0, 1, 1, 0, 70, 0, 0, 0]),
        ("%X", "h01", "", "", "hhh", [0, 0, 1, 1, 0, 70, 0, 0, 0]),
        ("%X", "hh01", "", "", "hhhh", [0, 0, 1, 1, 0, 70, 0, 0, 0]),
        ("%X", "1", "", "", "H", [0, 0, 1, 1, 0, 70, 0, 0, 0]),
        ("%X", "01", "", "", "HH", [0, 0, 1, 1, 0, 70, 0, 0, 0]),
        ("%X", "H13", "", "", "HHH", [0, 0, 13, 1, 0, 70, 0, 0, 0]),
        ("%X", "0", "", "", "m", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%X", "00", "", "", "mm", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%X", "m00", "", "", "mmm", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%X", "0", "", "", "s", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%X", "00", "", "", "ss", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%X", "s00", "", "", "sss", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%X", "T", "", "", "t", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%X", "TAM", "", "", "tt", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        (
            "%X",
            "TAM",
            "",
            "",
            "ttttttttt",
            [0, 0, 0, 1, 0, 70, 0, 0, 0],
        ),
        ("%X", "TAM", "", "", "a", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%X", "TAM", "", "", "aaaaa", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%X", "TAM", "", "", "A", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%X", "TAM", "", "", "AAAAA", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%x", "1", "d", "", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%x", "01", "dd", "", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%x", "D1", "ddd", "", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%x", "Day1", "dddd", "", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%x", "dDay1", "ddddd", "", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%x", "1", "M", "", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%x", "01", "MM", "", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%x", "M1", "MMM", "", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%x", "Mon1", "MMMM", "", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%x", "MMon1", "MMMMM", "", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%x", "y", "y", "", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%x", "70", "yy", "", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%x", "y70", "yyy", "", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%x", "1970", "yyyy", "", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%x", "y1970", "yyyyy", "", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        (
            "%x",
            "ggggggggggg",
            "ggggggggggg",
            "",
            "",
            [0, 0, 0, 1, 0, 70, 0, 0, 0],
        ),
        ("%#x", "1", "", "d", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%#x", "01", "", "dd", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%#x", "D1", "", "ddd", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%#x", "Day1", "", "dddd", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        (
            "%#x",
            "dDay1",
            "",
            "ddddd",
            "",
            [0, 0, 0, 1, 0, 70, 0, 0, 0],
        ),
        ("%#x", "1", "", "M", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%#x", "01", "", "MM", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%#x", "M1", "", "MMM", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%#x", "Mon1", "", "MMMM", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        (
            "%#x",
            "MMon1",
            "",
            "MMMMM",
            "",
            [0, 0, 0, 1, 0, 70, 0, 0, 0],
        ),
        ("%#x", "y", "", "y", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%#x", "70", "", "yy", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%#x", "y70", "", "yyy", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        ("%#x", "1970", "", "yyyy", "", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
        (
            "%#x",
            "y1970",
            "",
            "yyyyy",
            "",
            [0, 0, 0, 1, 0, 70, 0, 0, 0],
        ),
        ("%r", "z", "x", "y", "z", [0, 0, 0, 1, 0, 70, 0, 0, 0]),
    ];
    let names = |p: &'static str, n: usize| -> Vec<&'static [u8]> {
        (1..=n)
            .map(|i| &*Box::leak(format!("{p}{i}").into_bytes().into_boxed_slice()))
            .collect()
    };
    for ucrt in [true, false] {
        let (d, day, m, mon, am, pm) = if ucrt {
            ("D", "Day", "M", "Mon", "TAM", "TPM")
        } else {
            ("d", "day", "m", "mon", "tam", "tpm")
        };
        let (sw, w, sm, mm) = (names(d, 7), names(day, 7), names(m, 12), names(mon, 12));
        for (i, (f, want, sd, dt, tt, v)) in t.iter().enumerate() {
            if !ucrt && f.starts_with("%r") {
                continue;
            }
            let td = TimeData {
                short_wday: sw.clone().try_into().unwrap(),
                wday: w.clone().try_into().unwrap(),
                short_mon: sm.clone().try_into().unwrap(),
                mon: mm.clone().try_into().unwrap(),
                am: am.as_bytes(),
                pm: pm.as_bytes(),
                short_date: sd.as_bytes(),
                date: dt.as_bytes(),
                time: tt.as_bytes(),
                cloc: false,
            };
            // msvcrt's lowercase names stand where ucrtbase's tests put uppercase ones
            let want = if ucrt {
                want.to_string()
            } else {
                want.replace("Day", "day")
                    .replace("Mon", "mon")
                    .replace("TAM", "tam")
                    .replace("D1", "d1")
                    .replace("M1", "m1")
                    .replace('T', "t")
            };
            let got = call::<u8>(256, f, &tm(*v), &td, ucrt).0;
            assert_eq!(
                got,
                Some(want.clone()),
                "{i}) ucrt {ucrt} {f:?} {sd:?}/{dt:?}/{tt:?}"
            );
            assert_eq!(
                call::<u16>(256, f, &tm(*v), &td, ucrt).0,
                Some(want),
                "wide {i}"
            );
        }
    }
}

#[test]
fn erange_leaves_wines_bytes() {
    let epoch = tm(EPOCH);
    let at = |max: usize, f: &str, wide: bool, ucrt: bool| {
        if wide {
            call::<u16>(max, f, &epoch, &C_TIME, ucrt)
        } else {
            call::<u8>(max, f, &epoch, &C_TIME, ucrt)
        }
    };
    let er = Some("<ERANGE>".to_string());
    // _snprintf truncation: the leading digits, then str[0] = 0
    assert_eq!(at(3, "%Y", false, false), (er.clone(), vec![0, b'9', b'7']));
    assert_eq!(at(3, "%Y", true, true), (er.clone(), vec![0, b'9', b'7']));
    // an exact fit leaves no room for the terminator
    assert_eq!(
        at(4, "%Y", false, false),
        (er.clone(), vec![0, b'9', b'7', b'0'])
    );
    assert_eq!(
        at(5, "%Y", false, false),
        (Some("1970".into()), b"1970\0".to_vec())
    );
    // _snprintf's terminator after a number that fits
    assert_eq!(
        at(6, "%d", false, false),
        (Some("01".into()), vec![b'0', b'1', 0, 0xaa, 0xaa, 0xaa])
    );
    // ucrtbase's strftime formats into a temporary buffer: only str[0] changes
    assert_eq!(at(3, "%Y", false, true), (er.clone(), vec![0, 0xaa, 0xaa]));
    // ucrtbase's C-locale %c recurses with str + ret: its ERANGE terminates there, not at str[0]
    let (r, b) = at(10, "ab%c", true, true);
    assert_eq!((r, &b[..3]), (er.clone(), &[b'a', b'b', 0][..]));
    // msvcrt wcsftime: _mbstowcs_l into max units, no terminator when the result fills them
    assert_eq!(
        at(3, "%Y", true, false),
        (Some("197".into()), b"197".to_vec())
    );
    assert_eq!(at(1, "%c%c%c%c%c", true, false), (er.clone(), vec![0]));
    assert_eq!(at(9, "%#c", true, false).0, Some("Thursday,".into()));
    // a long result in a big buffer
    let long = "%#c".repeat(20);
    assert_eq!(
        at(2000, &long, false, true).0.map(|s| s.len()),
        Some(20 * 35)
    );
    assert_eq!(at(600, &long, false, true).0, er);
    // NULL, zero sizes and non-ASCII formats go to Wine
    let f = [b'x', 0];
    let mut o = [0u8; 9];
    // SAFETY: NULL and zero-size buffers are refused before any access.
    unsafe {
        assert_eq!(
            strftime(core::ptr::null_mut(), 9, f.as_ptr(), &epoch, true),
            None
        );
        assert_eq!(strftime(o.as_mut_ptr(), 0, f.as_ptr(), &epoch, true), None);
        assert_eq!(
            strftime(o.as_mut_ptr(), 9, core::ptr::null(), &epoch, false),
            None
        );
    }
    assert_eq!(at(9, "\u{e9}", false, true).0, None);
    let mut w = [0u16; 9];
    // SAFETY: a 9-unit buffer.
    let r = unsafe { strftime_with(w.as_mut_ptr(), 9, &[0x101u16], &epoch, &C_TIME, true) };
    assert_eq!(r, None);
    // the NUL-terminated entry point
    let f: Vec<u16> = "%A %B\0".encode_utf16().collect();
    // SAFETY: a 9-unit buffer and a NUL-terminated format.
    let r = unsafe { strftime(w.as_mut_ptr(), 9, f.as_ptr(), &epoch, true) };
    assert_eq!(
        r,
        Some(StrftimeResult {
            ret: 0,
            errno: ERANGE
        })
    );
    let mut w = [0u16; 32];
    // SAFETY: as above.
    let r = unsafe { strftime(w.as_mut_ptr(), 32, f.as_ptr(), &epoch, true) };
    assert_eq!(r, Some(StrftimeResult { ret: 16, errno: 0 }));
    assert_eq!(String::from_utf16(&w[..16]).unwrap(), "Thursday January");
}

/// Howard Hinnant's `civil_from_days` (days since 1970-01-01): the reference calendar.
fn civil(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

struct Xs(u64);
impl Xs {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

#[test]
fn gmtime_matches_the_calendar() {
    let mut r = Xs(0x1234_5678_9abc_def1);
    let check = |t: i64| {
        let g = gmtime64(t, true).unwrap();
        let (y, m, d) = civil(t.div_euclid(86_400));
        let s = t.rem_euclid(86_400);
        assert_eq!(
            (
                g.tm_year as i64 + 1900,
                g.tm_mon as i64 + 1,
                g.tm_mday as i64
            ),
            (y, m, d),
            "{t}"
        );
        assert_eq!(
            (g.tm_hour as i64, g.tm_min as i64, g.tm_sec as i64),
            (s / 3600, s / 60 % 60, s % 60)
        );
        assert_eq!(
            g.tm_wday as i64,
            (t.div_euclid(86_400) + 4).rem_euclid(7),
            "{t}"
        );
        let jan1 = {
            let mut j = tm([0, 0, 0, 1, 0, g.tm_year, 0, 0, 0]);
            if (70..=1100).contains(&g.tm_year) {
                mkgmtime64(&mut j).unwrap()
            } else {
                t - i64::from(g.tm_yday) * 86_400 - s
            }
        };
        assert_eq!(i64::from(g.tm_yday), (t - s - jan1) / 86_400, "{t}");
        assert_eq!(g.tm_isdst, 0);
        if t >= 0 && g.tm_year <= 1100 {
            let mut back = g;
            back.tm_wday = 9;
            back.tm_yday = 999;
            back.tm_isdst = 1;
            assert_eq!(mkgmtime64(&mut back), Some(t), "{t}");
            assert_eq!(back, g);
        }
    };
    for t in [
        -43_200,
        -1,
        0,
        1,
        86_399,
        86_400,
        951_782_400,
        4_107_542_400,
        MAX_TIME64,
        MAX_TIME64 + 1_605_600,
    ] {
        check(t);
    }
    for _ in 0..200_000 {
        check((r.next() % (MAX_TIME64 as u64 + 1_648_800)) as i64 - 43_200);
    }
}

#[test]
fn gmtime_ranges() {
    let at =
        |t: i64, ucrt: bool| gmtime64(t, ucrt).map(|g| (g.tm_year, g.tm_hour, g.tm_min, g.tm_sec));
    assert_eq!(at(-1, true), Some((69, 23, 59, 59)));
    assert_eq!(at(-43_200, true), Some((69, 12, 0, 0)));
    assert_eq!(at(-43_201, true), None);
    assert_eq!(at(MAX_TIME64 + 1_605_600, true), Some((1101, 21, 59, 59)));
    assert_eq!(at(MAX_TIME64 + 1_605_601, true), None);
    assert_eq!(at(-1, false), None);
    assert_eq!(at(MAX_TIME64, false), Some((1101, 7, 59, 59)));
    assert_eq!(at(MAX_TIME64 + 1, false), None);
    assert_eq!(at(i64::MIN, true), None);
    assert_eq!(at(i64::MAX, true), None);
    // Wine's _gmtime32_s(-43200) widens first (Windows answers 70 / -12: a todo_wine)
    assert_eq!(at(i64::from(-43_200i32), true), Some((69, 12, 0, 0)));
    assert_eq!(gmtime64(0, false), Some(tm(EPOCH)));
}

#[test]
fn mkgmtime_like_wine() {
    let mk = |v: [i32; 9]| {
        let mut t = tm(v);
        (mkgmtime64(&mut t), t)
    };
    // Wine's test_gmtime: wday/yday recomputed, isdst ignored
    for dst in [0, -1, 1] {
        let (r, t) = mk([0, 0, 0, 1, 0, 70, 0, 0, dst]);
        assert_eq!(r, Some(0));
        assert_eq!((t.tm_wday, t.tm_yday, t.tm_isdst), (4, 0, 0));
    }
    let (r, t) = mk([41, 18, 0, 3, 0, 70, 0, 0, -1]);
    assert_eq!(r, Some(173_921));
    assert_eq!((t.tm_wday, t.tm_yday), (6, 2));
    // normalisation: the month folds into the year first, the rest through the tick sum
    let (r, t) = mk([0, 0, 0, 32, 0, 70, 0, 0, 0]);
    assert_eq!(r, Some(31 * 86_400));
    assert_eq!((t.tm_mon, t.tm_mday, t.tm_yday), (1, 1, 31));
    let (r, t) = mk([0, 0, 0, 1, -1, 71, 0, 0, 0]);
    assert_eq!(r, Some(334 * 86_400));
    assert_eq!((t.tm_year, t.tm_mon), (70, 11));
    let (r, t) = mk([0, 0, 0, 1, 25, 70, 0, 0, 0]);
    assert_eq!(r, Some(730 * 86_400 + 31 * 86_400));
    assert_eq!((t.tm_year, t.tm_mon), (72, 1));
    let (r, t) = mk([-1, 0, 0, 1, 0, 71, 0, 0, 0]);
    assert_eq!(r, Some(365 * 86_400 - 1));
    assert_eq!((t.tm_year, t.tm_mon, t.tm_mday, t.tm_sec), (70, 11, 31, 59));
    // before the epoch: the fields are rewritten, then EINVAL
    let (r, t) = mk([0, 0, 0, 0, 0, 70, 0, 0, 1]);
    assert_eq!(r, Some(-1));
    assert_eq!(
        (t.tm_year, t.tm_mon, t.tm_mday, t.tm_isdst),
        (69, 11, 31, 0)
    );
    // the year check comes before any field is rewritten (but after the month fold)
    let (r, t) = mk([5, 5, 5, 5, -13, 70, 9, 9, 9]);
    assert_eq!(r, Some(-1));
    assert_eq!(t, tm([5, 5, 5, 5, 11, 70, 9, 9, 9]));
    let (r, _) = mk([0, 0, 0, 1, 0, 1101, 0, 0, 0]);
    assert_eq!(r, Some(-1));
    let (r, t) = mk([0, 0, 0, 1, 11, 1100, 0, 0, 0]);
    assert_eq!(r, Some(32_535_216_000 - 31 * 86_400));
    assert_eq!(t.tm_yday, 334);
    // past 3000 through the day count: Wine still answers
    let (r, t) = mk([0, 0, 0, 32, 11, 1100, 0, 0, 0]);
    assert_eq!(r, Some(32_535_216_000));
    assert_eq!((t.tm_year, t.tm_mon, t.tm_mday), (1101, 0, 1));
    // declined: before 1601 (FileTimeToSystemTime fails), INT_MIN days
    let v = [0, 0, i32::MIN, 1, 30, 70, 0, 0, 0];
    assert_eq!(mk(v), (None, tm(v)));
    assert_eq!(mk([0, 0, 0, i32::MIN, 0, 70, 0, 0, 0]).0, None);
}
