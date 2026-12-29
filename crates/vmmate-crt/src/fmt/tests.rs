// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! crate::fmt's unit tests (Wine's answers).

use super::*;
use std::cell::RefCell;

mod float;
mod oracle;

fn no_report(e: i32) {
    panic!("unexpected report {e}");
}

fn fmt(o: u64, len: usize, f: &str, a: &[u64]) -> (Option<i32>, String) {
    let mut buf = vec![0x55u8; 300];
    let f = format!("{f}\0");
    // SAFETY: a NUL-terminated format, 8-byte argument slots, a 300-byte buffer.
    let r = unsafe {
        common_vsprintf(
            o,
            buf.as_mut_ptr(),
            len,
            f.as_ptr(),
            va(f.bytes().map(u32::from), a).as_ptr().cast(),
            &no_report,
            &no_float,
        )
    };
    let n = buf.iter().position(|&b| b == 0).unwrap_or(0);
    (r, String::from_utf8_lossy(&buf[..n]).into_owned())
}

/// `_vscprintf` (NULL buffer, INT_MAX): the length only.
fn measure(f: &str, a: &[u64]) -> Option<i32> {
    let f = format!("{f}\0");
    // SAFETY: as fmt; nothing written.
    unsafe {
        msvcrt_vsnprintf(
            core::ptr::null_mut::<u8>(),
            i32::MAX as usize,
            f.as_ptr(),
            va(f.bytes().map(u32::from), a).as_ptr().cast(),
            &no_float,
        )
    }
}

#[test]
fn integers_strings_pointers() {
    let s = b"hello\0";
    let sp = s.as_ptr() as u64;
    let cases: &[(&str, &[u64], &str)] = &[
        (
            "%d|%5d|%-5d|%05d|%+d|% d",
            &[42, 42, 42, (-42i64) as u64, 7, 7],
            "42|   42|42   |-0042|+7| 7",
        ),
        (
            "%x|%#x|%#08X|%o|%#o|%u",
            &[255, 255, 255, 8, 8, u64::from(u32::MAX)],
            "ff|0xff|0X0000FF|10|010|4294967295",
        ),
        (
            "%.0d|%.3d|%lld|%I64x|%hd",
            &[0, 5, (-1i64) as u64, u64::MAX, 70000],
            "|005|-1|ffffffffffffffff|4464",
        ),
        (
            "%s|%.3s|%8s|%-8s|%s",
            &[sp, sp, sp, sp, 0],
            "hello|hel|   hello|hello   |(null)",
        ),
        (
            "%c%c|%3c|%%|%p",
            &[b'a' as u64, b'b' as u64, b'z' as u64, 0x1234],
            if cfg!(target_pointer_width = "64") {
                "ab|  z|%|0000000000001234"
            } else {
                "ab|  z|%|00001234"
            },
        ),
        (
            "%*d|%-*d|%.*d",
            &[4, 1, (-4i64) as u64, 2, 3, 9],
            "   1|2   |009",
        ),
        ("%y%d", &[3], "y3"),
        ("%#.3o|%#o|%#.0o|%#5.3o", &[8, 0, 0, 1], "010|0||  001"),
        (
            "%#p|%.4p|%-20p|",
            &[0xab, 0xabcdef, 1],
            if cfg!(target_pointer_width = "64") {
                "0X00000000000000AB|0000|0000000000000001    |"
            } else {
                "0X000000AB|00AB|00000001            |"
            },
        ),
    ];
    for (f, a, want) in cases {
        let (r, got) = fmt(0, 300, f, a);
        assert_eq!(got, *want, "{f}");
        assert_eq!(r, Some(want.len() as i32), "{f}");
    }
    assert_eq!(fmt(0, 300, "%f", &[0]).0, None);
    assert_eq!(fmt(0, 300, "%ls", &[sp]).0, None);
    // truncation: Wine's -2, and the standard snprintf answer
    assert_eq!(fmt(0, 4, "abcdef", &[]), (Some(-2), "abc".into()));
    assert_eq!(fmt(2, 4, "abcdef", &[]), (Some(6), "abc".into()));
    assert_eq!(fmt(1, 6, "abcdef", &[]).0, Some(6));
}

/// Review finding (MEDIUM 1): a decline after partial output let Wine format from a buffer we
/// had already overwritten. prescan decides before anything is written.
#[test]
fn decline_writes_nothing() {
    let mut buf = *b"src\0..........................";
    let p = buf.as_mut_ptr();
    let args = [p as u64, 0x4000_0000_0000_0000];
    for f in ["%s and %f\0", "%s|%n\0", "%s|%ls\0", "%s|%lc\0"] {
        // SAFETY: buf holds the output; the argument string lies in it (the idiom).
        let r = unsafe {
            common_vsprintf(
                0,
                p,
                buf.len(),
                f.as_ptr(),
                va(f.bytes().map(u32::from), &args).as_ptr().cast(),
                &no_report,
                &no_float,
            )
        };
        assert_eq!(r, None, "{f}");
        assert_eq!(&buf[..4], b"src\0", "{f}: buffer untouched");
        // SAFETY: as above.
        let r = unsafe {
            msvcrt_vsnprintf(
                p,
                buf.len(),
                f.as_ptr(),
                va(f.bytes().map(u32::from), &args).as_ptr().cast(),
                &no_float,
            )
        };
        assert_eq!(r, None, "{f}");
        assert_eq!(&buf[..4], b"src\0", "{f}: buffer untouched");
    }
    // served: the source in the destination, copied in place as Wine's memmove does
    let a = [p as u64, 5];
    // SAFETY: as above.
    let r = unsafe {
        common_vsprintf(
            0,
            p,
            buf.len(),
            c"%s|%d".as_ptr().cast(),
            va("%s|%d".bytes().map(u32::from), &a).as_ptr().cast(),
            &no_report,
            &no_float,
        )
    };
    assert_eq!(r, Some(5));
    assert_eq!(&buf[..6], b"src|5\0");
    // a skipped invalid conversion is served; where the export reports it: declined first
    // SAFETY: formats and no arguments read.
    unsafe {
        let s = prescan(c"ab%y%d%%%-%".as_ptr().cast::<u8>(), Dialect::Msvcrt);
        assert!(s.invalid && !s.decline && !s.count);
        let mut out = Out::new(p, buf.len(), true);
        let r = printf(
            &mut out,
            c"x%yz".as_ptr().cast::<u8>(),
            &mut Args::new([0u64].as_ptr().cast()),
            Dialect::Msvcrt,
            true,
            &no_float,
        );
        assert_eq!(r, Done::Decline);
    }
    assert_eq!(&buf[..4], b"src|");
}

/// Review finding (MEDIUM 2): wide precisions over 21 overflow Wine's heap buffer; any
/// precision and width is ours now, with Wine's int arithmetic.
#[test]
fn large_precision_and_width() {
    let want = format!("{}5", "0".repeat(999));
    assert_eq!(fmt(0, 300, "%.1000d", &[5]).0, Some(-2));
    let mut big = vec![0x5555u16; 1200];
    let f: Vec<u16> = "%.1000d|%#.30x\0".encode_utf16().collect();
    // SAFETY: a 1200-unit buffer.
    let r = unsafe {
        common_vsprintf(
            4,
            big.as_mut_ptr(),
            big.len(),
            f.as_ptr(),
            va(f.iter().map(|&c| u32::from(c)), &[5u64, 255])
                .as_ptr()
                .cast(),
            &no_report,
            &no_float,
        )
    };
    let got = String::from_utf16_lossy(&big[..r.unwrap() as usize]);
    assert_eq!(got, format!("{want}|0x{}ff", "0".repeat(28)));
    assert_eq!(measure("%.1000d", &[5]), Some(1000));
    assert_eq!(measure("%-*d|", &[(-500i64) as u64, 1]), Some(501));
    assert_eq!(measure("%2000000000d", &[1]), Some(2_000_000_000));
    // width INT_MIN stays negative after Wine's negation; `width - len` wraps to INT_MAX
    // padding units and the count wraps with it (bounded by the buffer when there is one)
    assert_eq!(
        measure("%*d", &[u64::from(i32::MIN as u32), 1]),
        Some(i32::MIN)
    );
    assert_eq!(measure("%.*d", &[u64::from(i32::MIN as u32), 7]), Some(1));
    assert_eq!(measure("%#0*x", &[1000, 1]), Some(1000));
    // more digits than an int holds: Wine's wrapping width (here 1)
    assert_eq!(measure("%4294967297d", &[7]), Some(1));
    // a legacy buffer fills, then fails
    let mut b = [0u8; 8];
    // SAFETY: an 8-byte buffer.
    let r = unsafe {
        msvcrt_vsnprintf(
            b.as_mut_ptr(),
            8,
            c"%.20d".as_ptr().cast(),
            va("%.20d".bytes().map(u32::from), &[3u64]).as_ptr().cast(),
            &no_float,
        )
    };
    assert_eq!((r, &b), (Some(-1), b"00000000"));
}

/// The UCRT's NULL-buffer rule: count 0 measures, any other count is a parameter error.
#[test]
fn null_buffer_and_count() {
    let seen = RefCell::new(vec![]);
    let rep = |e: i32| seen.borrow_mut().push(e);
    let a = [0u64];
    let n = core::ptr::null_mut::<u8>();
    let f = c"abcd".as_ptr().cast::<u8>();
    // SAFETY: a format; nothing written.
    unsafe {
        assert_eq!(
            common_vsprintf(0, n, 0, f, a.as_ptr().cast(), &rep, &no_float),
            Some(4)
        );
        assert_eq!(
            common_vsprintf(2, n, 0, f, a.as_ptr().cast(), &rep, &no_float),
            Some(4)
        );
        assert_eq!(
            common_vsprintf(0, n, 10, f, a.as_ptr().cast(), &rep, &no_float),
            Some(-1)
        );
    }
    assert_eq!(*seen.borrow(), [EINVAL]);
}

struct Safe {
    reports: RefCell<Vec<i32>>,
    n_on: bool,
    /// what the Wine route answers, and its calls
    wine: Option<i32>,
    wine_calls: RefCell<Vec<(u64, usize)>>,
}

fn safe_env(n_on: bool, wine: Option<i32>) -> Safe {
    Safe {
        reports: RefCell::new(vec![]),
        n_on,
        wine,
        wine_calls: RefCell::new(vec![]),
    }
}

fn safe(s: &Safe, buf: &mut [u8], count: usize, f: &str, a: &[u64]) -> Option<i32> {
    assert!(count <= buf.len());
    let rep = |e: i32| s.reports.borrow_mut().push(e);
    let n_on = || s.n_on;
    let wine = |o: u64, n: usize| {
        s.wine_calls.borrow_mut().push((o, n));
        s.wine
    };
    let err = |e: i32| s.reports.borrow_mut().push(-e);
    let env = SafeEnv {
        report: &rep,
        errno: &err,
        count_output: &n_on,
        wine_c99: &wine,
        float: &no_float,
    };
    let f = format!("{f}\0");
    // SAFETY: buf holds count bytes.
    unsafe {
        common_vsprintf_s(
            0,
            buf.as_mut_ptr(),
            count,
            f.as_ptr(),
            va(f.bytes().map(u32::from), a).as_ptr().cast(),
            &env,
        )
    }
}

/// Review finding (MEDIUM 2): Wine's sprintf_s writes `buf[count]` on an exact fit and on every
/// error; ours never writes past `count` and answers as the UCRT does.
#[test]
fn sprintf_s() {
    let e = safe_env(false, None);
    let mut b = [b'#'; 8];
    assert_eq!(safe(&e, &mut b, 5, "ab%dd", &[1]), Some(4));
    assert_eq!(&b, b"ab1d\0###");
    // exact fit: no room for the NUL
    let mut b = [b'#'; 8];
    assert_eq!(safe(&e, &mut b, 4, "ab%dd", &[1]), Some(-1));
    assert_eq!(&b, b"\0b1d####", "emptied, nothing past count");
    assert_eq!(*e.reports.borrow(), [ERANGE]);
    // longer than count
    let e = safe_env(false, None);
    let mut b = [b'#'; 8];
    let s = c"abcdefgh".as_ptr() as u64;
    assert_eq!(safe(&e, &mut b, 3, "%s", &[s]), Some(-1));
    assert_eq!((b[0], &b[3..]), (0, &b"#####"[..]));
    assert_eq!(*e.reports.borrow(), [ERANGE]);
    // a %c whose padding does not fit: Wine ignores the error and "succeeds" unterminated
    let e = safe_env(false, None);
    let mut b = [b'#'; 8];
    assert_eq!(safe(&e, &mut b, 3, "|%*c", &[6, u64::from(b'x')]), Some(-1));
    assert_eq!((b[0], &b[3..]), (0, &b"#####"[..]));
    assert_eq!(*e.reports.borrow(), [ERANGE]);
    // parameter errors: no write past the first byte
    let e = safe_env(false, None);
    let mut b = [b'#'; 8];
    assert_eq!(safe(&e, &mut b, 0, "x", &[]), Some(-1));
    assert_eq!(b, [b'#'; 8]);
    assert_eq!(safe(&e, &mut b, 8, "a%yb", &[]), Some(-1));
    assert_eq!(&b, b"\0#######");
    let mut b = [b'#'; 8];
    assert_eq!(safe(&e, &mut b, 8, "a%nb", &[0]), Some(-1));
    assert_eq!(&b, b"\0#######");
    let rep = |x: i32| e.reports.borrow_mut().push(x);
    let env = SafeEnv {
        report: &rep,
        errno: &|_| panic!("errno"),
        count_output: &|| false,
        wine_c99: &|_, _| None,
        float: &no_float,
    };
    // SAFETY: NULL buffer / NULL format: rejected before any access.
    unsafe {
        let x = c"x".as_ptr().cast::<u8>();
        let n = core::ptr::null();
        assert_eq!(
            common_vsprintf_s(0, core::ptr::null_mut(), 8, x, n, &env),
            Some(-1)
        );
        assert_eq!(
            common_vsprintf_s(0, b.as_mut_ptr(), 8, core::ptr::null(), n, &env),
            Some(-1)
        );
    }
    assert_eq!(*e.reports.borrow(), [EINVAL; 5]);
    assert!(e.wine_calls.borrow().is_empty());
}

/// Formats only Wine serves run through Wine's bounded c99 writer, answered as sprintf_s.
#[test]
fn sprintf_s_wine_route() {
    for (wine, nul, want, report) in [
        (Some(3), true, Some(3), None),
        // fuzz seeds 25/27: Wine "ignored" a %C it could not convert after writing its
        // field padding, so its count stops before text it wrote (no NUL there): the UCRT's EILSEQ
        (Some(3), false, Some(-1), Some(-EILSEQ)),
        (Some(8), false, Some(-1), Some(ERANGE)),
        (Some(20), false, Some(-1), Some(ERANGE)),
        // Wine could not convert a string: EILSEQ in errno, no handler (negative: errno only)
        (Some(-1), false, Some(-1), Some(-EILSEQ)),
        (None, false, None, None),
    ] {
        let e = safe_env(true, wine);
        let mut b = [b'#'; 8];
        if nul {
            // what Wine's writer leaves: its text, then the NUL at the count
            b[wine.unwrap() as usize] = 0;
        }
        assert_eq!(safe(&e, &mut b, 8, "%f%n", &[0, 0]), want, "{wine:?} {nul}");
        assert_eq!(*e.wine_calls.borrow(), [(STANDARD_SNPRINTF_BEHAVIOR, 8)]);
        assert_eq!(e.reports.borrow().first().copied(), report);
        if want == Some(-1) {
            assert_eq!(b[0], 0, "emptied");
        }
    }
}

fn wfmt(o: u64, f: &str, a: &[u64]) -> (Option<i32>, String) {
    let mut buf = vec![0x5555u16; 300];
    let f: Vec<u16> = f.encode_utf16().chain([0]).collect();
    // SAFETY: as fmt.
    let r = unsafe {
        common_vsprintf(
            o,
            buf.as_mut_ptr(),
            300,
            f.as_ptr(),
            va(f.iter().map(|&c| u32::from(c)), a).as_ptr().cast(),
            &no_report,
            &no_float,
        )
    };
    let n = buf.iter().position(|&b| b == 0).unwrap_or(0);
    (r, String::from_utf16_lossy(&buf[..n]))
}

#[test]
fn wide() {
    let w: Vec<u16> = "wide\u{e9}".encode_utf16().chain([0]).collect();
    let wp = w.as_ptr() as u64;
    // legacy wide specifiers (MSVC's default): %s is wide; ISO: %s is narrow (declined)
    assert_eq!(
        wfmt(4, "<%-7s|%ls|%.2ws>", &[wp, wp, wp]),
        (Some(18), "<wide\u{e9}  |wide\u{e9}|wi>".into())
    );
    assert_eq!(wfmt(0, "%s", &[wp]).0, None);
    assert_eq!(
        wfmt(0, "%S|%ls", &[wp, wp]),
        (Some(11), "wide\u{e9}|wide\u{e9}".into())
    );
    assert_eq!(
        wfmt(
            4,
            "%c%lc|%5d|%#x|%s",
            &[0x263a, 0x41, (-3i64) as u64, 255, 0]
        ),
        (Some(20), "\u{263a}A|   -3|0xff|(null)".into())
    );
    assert_eq!(wfmt(4, "%hs", &[wp]).0, None);
}

/// Review WX-2d: `hh` is `char` in the UCRT (300 -> 44), `short` in Wine's and msvcrt.dll's parser.
#[test]
fn hh_is_char_in_ucrt() {
    let a = [300u64, 300, (-200i64) as u64];
    assert_eq!(
        fmt(0, 300, "%hhd|%hhu|%hhx", &a),
        (Some(8), "44|44|38".into())
    );
    assert_eq!(fmt(0, 300, "%hd", &[70000]).1, "4464");
    let mut b = [0u8; 32];
    // SAFETY: a 32-byte buffer.
    let r = unsafe {
        msvcrt_vsnprintf(
            b.as_mut_ptr(),
            32,
            c"%hhd|%hhu".as_ptr().cast(),
            va("%hhd|%hhu".bytes().map(u32::from), &a).as_ptr().cast(),
            &no_float,
        )
    };
    assert_eq!((r, &b[..8]), (Some(7), &b"300|300\0"[..]));
    // also on the _s path (no second scan) and the wide API
    let e = safe_env(false, None);
    let mut b = [b'#'; 8];
    assert_eq!(safe(&e, &mut b, 8, "%hhd", &[300]), Some(2));
    assert_eq!(&b[..3], b"44\0");
    assert_eq!(wfmt(4, "%hhi", &[255]), (Some(2), "-1".into()));
}

/// Wine's ucrtbase printf test (test_printf_legacy_wide, printf.c:559-578): %Z
/// prints a counted string (ANSI_STRING or UNICODE_STRING pointer). The face skipped it as an
/// invalid conversion ("Z Z"); it now declines the call to Wine, narrow and wide, in both CRTs.
#[test]
fn counted_string_declines_to_wine() {
    #[repr(C)]
    struct Counted {
        len: u16,
        max: u16,
        buf: *const u8,
    }
    let narrow = Counted {
        len: 4,
        max: 5,
        buf: c"abcd".as_ptr().cast(),
    };
    let p = &narrow as *const Counted as u64;
    for o in [0, LEGACY_WIDE_SPECIFIERS] {
        assert_eq!(fmt(o, 20, "%hZ %Z", &[p, p]).0, None, "{o:#x}");
        assert_eq!(wfmt(o, "%hZ %Z", &[p, p]).0, None, "{o:#x}");
    }
    assert_eq!(fmt(0, 20, "x%5.2Z|%d", &[p, 1]).0, None);
    // SAFETY: NUL-terminated formats, nothing read.
    unsafe {
        let s = prescan(c"%Z".as_ptr().cast::<u8>(), Dialect::Msvcrt);
        assert!(s.decline && !s.invalid);
    }
}

/// Fuzz finding (printf_s target): a `%c` whose put overflows counts 0 and the
/// run goes on (printf.h "ignore conversion error"), so Wine returns the length before it with the
/// buffer full and unterminated (wcs.c `vsnprintf_s_l_opt` only fails on `ret < 0 || ret == len`).
/// We follow native UCRT, which fails it as any overflow (decided 2026-11-05).
#[test]
fn vsnprintf_s_char_overflow_fails_as_native() {
    let mut buf = [0x5au8; 8];
    let f = b"0.|%5c\0";
    let a = va(f.iter().map(|&c| u32::from(c)), &[u64::from(b'X')]);
    // SAFETY: a 7-byte buffer, a NUL-terminated format, one argument.
    let r = unsafe {
        vsnprintf_s::<u8>(
            buf.as_mut_ptr(),
            7,
            6,
            f.as_ptr(),
            a.as_ptr().cast(),
            Dialect::Ucrt(0),
            &no_report,
            &no_float,
        )
    };
    // native: -1 and a terminated buffer, as every other overflow (Wine: 3, unterminated)
    assert_eq!(r, Some(-1));
    assert_eq!(&buf, b"0.|   \0\x5a");
}
