// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! Wine's scanf tables: dlls/ucrtbase/tests/scanf.c (`test_sscanf`, all three option sets) and
//! dlls/msvcrt/tests/scanf.c (`test_sscanf`, `test_sscanf_s`, `test_swscanf`,
//! `test_swscanf_s`), with Wine 11.0's answers where a `todo_wine` or a later Wine marks Windows
//! (or Wine 11.18) differing.

use super::*;

const ALL: usize = usize::MAX;
const FLAGS: [u64; 3] = [0, LEGACY_WIDE_SPECIFIERS, LEGACY_MSVCRT_COMPATIBILITY];

fn z<T: Copy + Default>(s: &[T]) -> Vec<T> {
    let mut v = s.to_vec();
    v.push(T::default());
    v
}

fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn call<C: Unit + Default>(
    input: &[C],
    len: usize,
    fmt: &[C],
    args: &[u64],
    o: ScanOpts,
) -> Option<i32> {
    let (i, f) = (z(input), z(fmt));
    // SAFETY: NUL-terminated strings and an argument per conversion.
    unsafe {
        vsscanf(
            i.as_ptr(),
            len,
            f.as_ptr(),
            crate::fmt::va_scan(args).as_ptr().cast(),
            o,
        )
    }
}

/// `__stdio_common_vsscanf(options, input, len, fmt, NULL, args)` in the "C" locale.
fn u(opt: u64, input: &[u8], len: usize, fmt: &[u8], args: &[u64]) -> Option<i32> {
    call(input, len, fmt, args, ScanOpts::ucrtbase(opt, b'.', true))
}

fn uw(opt: u64, input: &[u16], len: usize, fmt: &[u16], args: &[u64]) -> Option<i32> {
    call(input, len, fmt, args, ScanOpts::ucrtbase(opt, b'.', true))
}

/// msvcrt.dll's `sscanf` (`secure`: `sscanf_s`).
fn m(secure: bool, input: &[u8], fmt: &[u8], args: &[u64]) -> Option<i32> {
    call(input, ALL, fmt, args, ScanOpts::msvcrt(secure, b'.', true))
}

fn mw(secure: bool, input: &[u16], fmt: &[u16], args: &[u64]) -> Option<i32> {
    call(input, ALL, fmt, args, ScanOpts::msvcrt(secure, b'.', true))
}

fn a<T>(p: &mut T) -> u64 {
    p as *mut T as u64
}

fn cstr(b: &[u8]) -> &[u8] {
    &b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())]
}

#[test]
fn ucrtbase_pointer_and_hex() {
    for o in FLAGS {
        let mut r = 0i32;
        assert_eq!(u(o, b"", ALL, b"%d", &[a(&mut r)]), Some(-1));
        for (s, f, v) in [
            (&b"000000000046F170"[..], &b"%p"[..], 0x46f170u64),
            (b"0046F171", b"%p", 0x46f171),
            (b"46F172", b"%p", 0x46f172),
            (b"0x46F173", b"%p", 0), // todo_wine: Windows 0x46f173
            (b"-46F174", b"%p", 0x46f174u64.wrapping_neg()),
            (b"+46F175", b"%p", 0x46f175),
            (b"1233", b"%p", 0x1233),
            (b"1234", b"%P", 0x1234), // todo_wine: Windows returns 0
        ] {
            // %p stores a pointer: 4 bytes on i386 (Wine's I64_prefix only when 64-bit)
            let mut p = 0xdeadusize;
            assert_eq!(u(o, s, ALL, f, &[a(&mut p)]), Some(1), "{s:?}");
            assert_eq!(p, v as usize, "{s:?}");
        }
        for (s, v) in [
            (&b"0x519"[..], 0x519),
            (b"0x51a", 0x51a),
            (b"0x51g", 0x51),
            (b"-1", -1),
        ] {
            r = 0;
            assert_eq!(u(o, s, ALL, b"%x", &[a(&mut r)]), Some(1));
            assert_eq!(r, v);
        }
        // todo_wine: Windows returns 0
        r = 0;
        assert_eq!(u(o, b"\"%12@", ALL, b"%\"%%%d%@", &[a(&mut r)]), Some(1));
        assert_eq!(r, 12);
    }
}

#[test]
fn ucrtbase_floats() {
    for o in FLAGS {
        let (mut f1, mut f2) = (0f32, 0f32);
        assert_eq!(
            u(
                o,
                b"-82.626701 27.760000",
                ALL,
                b"%f%f",
                &[a(&mut f1), a(&mut f2)]
            ),
            Some(2)
        );
        assert_eq!((f1, f2), (-82.6267f32, 27.76f32));
        let mut d = 0f64;
        assert_eq!(u(o, b"32.715000", ALL, b"%lf", &[a(&mut d)]), Some(1));
        assert_eq!(d, 32.715);
        d = 0.0;
        assert_eq!(u(o, b"32.715000", ALL, b"%Lf", &[a(&mut d)]), Some(1));
        assert_eq!(d, 32.715);
        assert_eq!(u(o, b"1.1e-30", ALL, b"%lf", &[a(&mut d)]), Some(1));
        assert_eq!(d, 1.1e-30);
        let mut n = 0i32;
        assert_eq!(u(o, b"0.1", 3, b"%lf%n", &[a(&mut d), a(&mut n)]), Some(1));
        assert_eq!((d, n), (0.1, 3));
        assert_eq!(u(o, b"a", ALL, b"%lf%n", &[a(&mut d), a(&mut n)]), Some(0));
        let mut c = 0u8;
        assert_eq!(
            u(
                o,
                b"aa",
                ALL,
                b"%c%lf%n",
                &[a(&mut c), a(&mut d), a(&mut n)]
            ),
            Some(1)
        );
        assert_eq!(
            u(
                o,
                b"a0e",
                ALL,
                b"%c%lf%n",
                &[a(&mut c), a(&mut d), a(&mut n)]
            ),
            Some(1)
        );
        d = 1.0;
        assert_eq!(u(o, b"0.", ALL, b"%lf%n", &[a(&mut d), a(&mut n)]), Some(1));
        assert_eq!((d, n), (0.0, 2));
        d = 1.0;
        assert_eq!(u(o, b"0.", 2, b"%lf%n", &[a(&mut d), a(&mut n)]), Some(1));
        assert_eq!((d, n), (0.0, 2));
        assert_eq!(
            u(o, b"1e", ALL, b"%lf%n", &[a(&mut d), a(&mut n)]),
            Some(-1)
        );
        assert_eq!(u(o, b"1e ", 2, b"%lf%n", &[a(&mut d), a(&mut n)]), Some(-1));
        assert_eq!(
            u(o, b"1e+", ALL, b"%lf%n", &[a(&mut d), a(&mut n)]),
            Some(-1)
        );
        for s in [&b"inf"[..], b"infa"] {
            d = 0.0;
            assert_eq!(u(o, s, ALL, b"%lf%n", &[a(&mut d), a(&mut n)]), Some(1));
            assert_eq!((d, n), (f64::INFINITY, 3));
        }
        assert_eq!(
            u(o, b"infi", ALL, b"%lf%n", &[a(&mut d), a(&mut n)]),
            Some(-1)
        );
    }
}

#[test]
fn ucrtbase_strings_and_sets() {
    for o in FLAGS {
        let mut b = [0u8; 100];
        let mut b1 = [0u8; 100];
        assert_eq!(u(o, b"  Waverly", ALL, b"%*c%[^\n]", &[a(&mut b)]), Some(1));
        assert_eq!(cstr(&b), b" Waverly");
        assert_eq!(
            u(o, b"abcefgdh", ALL, b"%*[a-cg-e]%c", &[a(&mut b)]),
            Some(1)
        );
        assert_eq!(b[0], b'd');
        assert_eq!(
            u(o, b"abcefgdh", ALL, b"%*[a-cd-dg-e]%c", &[a(&mut b)]),
            Some(1)
        );
        assert_eq!(b[0], b'h');
        b[..4].copy_from_slice(b"foo\0");
        b1[..4].copy_from_slice(b"bar\0");
        assert_eq!(u(o, b"a", ALL, b"%s%s", &[a(&mut b), a(&mut b1)]), Some(1));
        assert_eq!((cstr(&b), cstr(&b1)), (&b"a"[..], &b"bar"[..]));
        let mut n = 0i32;
        assert_eq!(
            u(
                o,
                b"abc   def",
                ALL,
                b"%s %n%s",
                &[a(&mut b), a(&mut n), a(&mut b1)]
            ),
            Some(2)
        );
        assert_eq!((cstr(&b), n, cstr(&b1)), (&b"abc"[..], 6, &b"def"[..]));
        assert_eq!(
            u(
                o,
                b"test=value\xda",
                ALL,
                b"%[^=] = %[^;]",
                &[a(&mut b), a(&mut b1)]
            ),
            Some(2)
        );
        assert_eq!((cstr(&b), cstr(&b1)), (&b"test"[..], &b"value\xda"[..]));
        // Wine 11.0 reads a narrow set's members as signed chars: a range or member above 0x7f
        // adds nothing (Windows and Wine 11.18, which added these two rows: 1, "123" and the
        // three bytes)
        b[0] = b'x';
        assert_eq!(u(o, b"123", ALL, b"%[\x01-\xff]", &[a(&mut b)]), Some(0));
        assert_eq!(b[0], 0);
        b[0] = b'x';
        assert_eq!(
            u(o, b"\xf0\xf1\xf2", ALL, b"%[\xff-\xf1\xf0]", &[a(&mut b)]),
            Some(0)
        );
        assert_eq!(b[0], 0);
        assert_eq!(u(o, b"\xf0\xf1z", ALL, b"%[^\xf0a]", &[a(&mut b)]), Some(1));
        assert_eq!(cstr(&b), b"\xf0\xf1z");
    }
}

#[test]
fn ucrtbase_integers() {
    for o in FLAGS {
        let (mut r, mut n, mut h, mut mi) = (0i32, 0i32, 0i32, 0i32);
        assert_eq!(
            u(o, b"21:59:20", ALL, b"%d%n", &[a(&mut r), a(&mut n)]),
            Some(1)
        );
        assert_eq!((r, n), (21, 2));
        assert_eq!(u(o, b":59:20", ALL, b"%*c%n", &[a(&mut n)]), Some(0));
        assert_eq!(n, 1);
        let mut x = 0xdeadbeefu32;
        assert_eq!(u(o, b"12345678", ALL, b"%hd", &[a(&mut x)]), Some(1));
        assert_eq!(x, 0xdead614e);
        x = 0xdeadbeef;
        assert_eq!(u(o, b"12345678", ALL, b"%hhd", &[a(&mut x)]), Some(1));
        assert_eq!(x, 0xdeadbe4e);
        let mut q = 0i64;
        assert_eq!(u(o, b"12345678901234", ALL, b"%lld", &[a(&mut q)]), Some(1));
        assert_eq!(q, 12345678901234);
        for (s, f, v) in [
            (&b"123"[..], &b"%i"[..], 123),
            (b"-1", b"%i", -1),
            (b"123", b"%d", 123),
            (b"-1", b"%d", -1),
            (b"017", b"%i", 15),
            (b"0x17", b"%i", 23),
            (b"-1", b"%o", -1),
            (b"-1", b"%u", -1),
        ] {
            r = 0;
            assert_eq!(u(o, s, ALL, f, &[a(&mut r)]), Some(1));
            assert_eq!(r, v);
        }
        let mut c = 0x55u8;
        assert_eq!(u(o, b"a", ALL, b"%c", &[a(&mut c)]), Some(1));
        assert_eq!(c, b'a');
        assert_eq!(u(o, b" a", ALL, b"%c", &[a(&mut c)]), Some(1));
        assert_eq!(c, b' ');
        c = 0x55;
        assert_eq!(
            u(
                o,
                b"18:59",
                ALL,
                b"%d:%d%c",
                &[a(&mut h), a(&mut mi), a(&mut c)]
            ),
            Some(2)
        );
        assert_eq!((h, mi, c), (18, 59, 0x55));
        assert_eq!(
            u(
                o,
                b"3:45",
                ALL,
                b"%d:%d%n",
                &[a(&mut h), a(&mut mi), a(&mut n)]
            ),
            Some(2)
        );
        assert_eq!((h, mi, n), (3, 45, 4));
        let mut zs = usize::MAX;
        assert_eq!(u(o, b"1", ALL, b"%zd", &[a(&mut zs)]), Some(1));
        assert_eq!(zs, 1);
        q = 0;
        assert_eq!(
            u(o, b"12345678901234", ALL, b"%I64d", &[a(&mut q)]),
            Some(1)
        );
        assert_eq!(q, 12345678901234);
        r = 0;
        assert_eq!(
            u(o, b"12345678901234", ALL, b"%I32d", &[a(&mut r)]),
            Some(1)
        );
        assert_eq!(r, 12345678901234i64 as i32);
        let mut ps = 0usize;
        assert_eq!(u(o, b"0x87654321", ALL, b"%Ix", &[a(&mut ps)]), Some(1));
        assert_eq!(ps, 0x87654321);
        assert_eq!(u(o, b"0x123456789", ALL, b"%Ix", &[a(&mut ps)]), Some(1));
        assert_eq!(ps, 0x123456789u64 as usize);
        let mut p = 0u64;
        assert_eq!(
            u(o, b"0xfefefefefefefefe", ALL, b"%jx", &[a(&mut p)]),
            Some(1)
        );
        assert_eq!(p, 0xfefefefefefefefe);
    }
}

#[test]
fn msvcrt_sscanf() {
    let mut b = [0u8; 100];
    let mut b1 = [b'a'; 100];
    let mut r = 0i32;
    assert_eq!(m(false, b"", b"%d", &[a(&mut r)]), Some(-1));
    assert_eq!(m(false, b" \t\n\n", b"%s", &[a(&mut b)]), Some(-1));
    assert_eq!(
        m(false, b"test\n", b"%s%c", &[a(&mut b), a(&mut b1)]),
        Some(2)
    );
    assert_eq!(b1[0], b'\n');
    for (s, f, v) in [
        (&b"000000000046F170"[..], &b"%p"[..], 0x46f170u64),
        (b"0x46F173", b"%p", 0),
        (b"-46F174", b"%p", 0x46f174u64.wrapping_neg()),
        (b"1234", b"%P", 0x1234),
    ] {
        let mut p = 0xdeadusize;
        assert_eq!(m(false, s, f, &[a(&mut p)]), Some(1));
        assert_eq!(p, v as usize);
    }
    r = 0;
    assert_eq!(m(false, b"\"%12@", b"%\"%%%d%@", &[a(&mut r)]), Some(1));
    assert_eq!(r, 12);
    let (mut f1, mut f2) = (0f32, 0f32);
    assert_eq!(
        m(
            false,
            b"-82.626701 27.760000",
            b"%f%f",
            &[a(&mut f1), a(&mut f2)]
        ),
        Some(2)
    );
    assert_eq!((f1, f2), (-82.6267f32, 27.76f32));
    let mut d = 1f64;
    assert_eq!(m(false, b"", b"%lf", &[a(&mut d)]), Some(-1));
    assert_eq!(d, 1.0);
    assert_eq!(m(false, b"1.1e-30", b"%lf", &[a(&mut d)]), Some(1));
    assert_eq!(d, 1.1e-30);
    // msvcrt.dll's grammar has no infinity, nan or hexadecimal, but takes a 'd' exponent
    assert_eq!(m(false, b"inf", b"%lf", &[a(&mut d)]), Some(0));
    d = 0.0;
    assert_eq!(
        m(false, b"0x10", b"%lf%s", &[a(&mut d), a(&mut b)]),
        Some(2)
    );
    assert_eq!((d, cstr(&b)), (0.0, &b"x10"[..]));
    assert_eq!(m(false, b"1.5d2", b"%lf", &[a(&mut d)]), Some(1));
    assert_eq!(d, 150.0);
    assert_eq!(
        m(
            false,
            b" St. Petersburg, Florida\n",
            b"%*c%[^\n]",
            &[a(&mut b)]
        ),
        Some(1)
    );
    assert_eq!(cstr(&b), b"St. Petersburg, Florida");
    for (s, f, v) in [
        (&b"-123"[..], &b"%[-0-9]"[..], &b"-123"[..]),
        (b"-321", b"%[0-9-]", b"-321"),
        (b"-4123", b"%[1-2-4]", b"-412"),
        (b"-456123", b"%[1-2-45-6]", b"-45612"),
    ] {
        assert_eq!(m(false, s, f, &[a(&mut b)]), Some(1));
        assert_eq!(cstr(&b), v);
    }
    b1[0] = b'b';
    assert_eq!(m(false, b"a", b"%s%s", &[a(&mut b), a(&mut b1)]), Some(1));
    assert_eq!((&b[..2], b1[0]), (&b"a\0"[..], b'b'));
    for (f, v) in [
        (&b"%hd"[..], 0xdead614eu32),
        (b"%02hd", 0xdead000c),
        (b"%h02d", 0xdead000c),
        (b"%000h02d", 0xdead000c),
        (b"%2h0d", 0xdead614e),
        (b"%hhd", 0xbc614e),
    ] {
        let mut x = 0xdeadbeefu32;
        assert_eq!(m(false, b"12345678", f, &[a(&mut x)]), Some(1));
        assert_eq!(x, v, "{f:?}");
    }
    let mut n = 0i32;
    assert_eq!(
        m(
            false,
            b"abc   def",
            b"%s %n%s",
            &[a(&mut b), a(&mut n), a(&mut b1)]
        ),
        Some(2)
    );
    assert_eq!((cstr(&b), n, cstr(&b1)), (&b"abc"[..], 6, &b"def"[..]));
    assert_eq!(
        m(false, b"\x81\x82test", b"\x81%\x82%s", &[a(&mut b)]),
        Some(1)
    );
    assert_eq!(cstr(&b), b"test");
    let mut q = 0u64;
    assert_eq!(
        m(false, b"0xfefefefefefefefe", b"%jx", &[a(&mut q)]),
        Some(1)
    );
    assert_eq!(q, 0xfefefefefefefefe);
}

#[test]
fn msvcrt_sscanf_s() {
    let mut i = 0i32;
    let mut b = [0u8; 100];
    assert_eq!(m(true, b"123", b"%d", &[a(&mut i)]), Some(1));
    assert_eq!(i, 123);
    assert_eq!(m(true, b"123", b"%s", &[a(&mut b), 100]), Some(1));
    assert_eq!(cstr(&b), b"123");
    assert_eq!(m(true, b"123", b"%s", &[a(&mut b), 3]), Some(0));
    assert_eq!(b[0], 0);
    b = [b'a'; 100];
    assert_eq!(m(true, b"123", b"%3c", &[a(&mut b), 2]), Some(0));
    assert_eq!(&b[..3], b"\x002a");
    b[3] = b'a';
    b[4] = 0;
    m(true, b"123", b"%3c", &[a(&mut b), 3]);
    assert_eq!(cstr(&b), b"123a");
    i = 1;
    assert_eq!(
        m(true, b"123 123", b"%s %d", &[a(&mut b), 2, a(&mut i)]),
        Some(0)
    );
    assert_eq!(i, 1);
    assert_eq!(
        m(true, b"123 123", b"%d %s", &[a(&mut i), a(&mut b), 2]),
        Some(1)
    );
    assert_eq!(i, 123);
    // ucrtbase's secure option is the same code
    assert_eq!(u(SECURECRT, b"123", ALL, b"%s", &[a(&mut b), 3]), Some(0));
}

#[test]
fn msvcrt_swscanf() {
    let mut r = 0i32;
    // Windows' msvcrt.dll returns 0 (the test's broken()), Wine EOF
    assert_eq!(mw(false, &[], &w("%d"), &[a(&mut r)]), Some(-1));
    let mut res = [0u16; 100];
    // msvcrt.dll (_MSVCR_VER < 80): no EOF for a wide string at the end
    assert_eq!(mw(false, &w(" \t\n\n"), &w("%s"), &[a(&mut res)]), Some(0));
    let mut c = 0u16;
    assert_eq!(
        mw(
            false,
            &[0x61, 0x1234, 0x1234, 0x62],
            &[0x61, 0x1234, 0x25, 0x1234, 0x25, 0x63],
            &[a(&mut c)]
        ),
        Some(1)
    );
    assert_eq!(c, 0x62);
    // 0x85 is a space only from _MSVCR_VER 140
    assert_eq!(mw(false, &[0x85, 0x35], &w("%d"), &[a(&mut r)]), Some(0));
    assert_eq!(uw(0, &[0x85, 0x35], ALL, &w("%d"), &[a(&mut r)]), Some(1));
    assert_eq!(r, 5);
}

#[test]
fn swscanf_s() {
    let mut o = [0u16, u16::from(b'b')];
    assert_eq!(mw(true, &w("a1"), &w("%c"), &[a(&mut o), 1]), Some(1));
    assert_eq!(o, [u16::from(b'a'), u16::from(b'b')]);
    assert_eq!(mw(true, &w("a1"), &w("%[a-z]"), &[a(&mut o), 1]), Some(0));
    assert_eq!(mw(true, &w("a1"), &w("%[a-z]"), &[a(&mut o), 2]), Some(1));
    assert_eq!(o, [u16::from(b'a'), 0]);
}

#[test]
fn ucrtbase_wide() {
    let mut r = 0i32;
    assert_eq!(uw(0, &[], ALL, &w("%d"), &[a(&mut r)]), Some(-1));
    let mut res = [0u16; 100];
    // _MSVCR_VER >= 80: EOF
    assert_eq!(
        uw(0, &w(" \t\n\n"), ALL, &w("%s"), &[a(&mut res)]),
        Some(-1)
    );
    let mut nb = [0u8; 8];
    assert_eq!(
        uw(0, &w("hi\u{20ac} x"), ALL, &w("%S"), &[a(&mut nb)]),
        Some(1)
    );
    assert_eq!(cstr(&nb), b"hi\xac");
    let mut res2 = [0u16; 8];
    assert_eq!(
        uw(
            0,
            &w("5\u{3000}\u{2028}x\u{2029}"),
            ALL,
            &w("%d%s"),
            &[a(&mut r), a(&mut res2)]
        ),
        Some(2)
    );
    assert_eq!((r, &res2[..2]), (5, &[u16::from(b'x'), 0][..]));
    let mut d = 0f64;
    assert_eq!(
        uw(0, &w(" -1.5e3x"), ALL, &w("%lf%n"), &[a(&mut d), a(&mut r)]),
        Some(1)
    );
    assert_eq!((d, r), (-1500.0, 7));
    // Wine's hex2int takes a char: U+1234 is the hexadecimal digit 4
    assert_eq!(
        uw(0, &[0x30, 0x58, 0x1234], ALL, &w("%lf"), &[a(&mut d)]),
        Some(1)
    );
    assert_eq!(d, 4.0);
}

#[test]
fn hex_floats_and_quirks() {
    let mut d = 0f64;
    let mut c = 0u8;
    assert_eq!(u(0, b"0x1.8p1", ALL, b"%lf", &[a(&mut d)]), Some(1));
    assert_eq!(d, 3.0);
    // fpnum_parse16 does not put back the character after the digits when no 'p' follows
    assert_eq!(
        u(0, b"0x1gz", ALL, b"%lf%c", &[a(&mut d), a(&mut c)]),
        Some(2)
    );
    assert_eq!((d, c), (1.0, b'g'));
    let mut f = 0f32;
    assert_eq!(u(0, b"nan", ALL, b"%f", &[a(&mut f)]), Some(1));
    assert_eq!(f.to_bits(), 0x7fff_ffff);
    assert_eq!(u(0, b"-0", ALL, b"%lf", &[a(&mut d)]), Some(1));
    assert_eq!(d.to_bits(), (-0.0f64).to_bits());
    let long = [b'1'; 900];
    assert_eq!(u(0, &long, ALL, b"%lf", &[a(&mut d)]), Some(1));
    assert_eq!(d, f64::INFINITY);
    let mut tiny = b"0.".to_vec();
    tiny.extend([b'0'; 400]);
    tiny.push(b'5');
    assert_eq!(u(0, &tiny, ALL, b"%lf", &[a(&mut d)]), Some(1));
    assert_eq!(d, 0.0);
}

#[test]
fn declines() {
    let mut r = 0i32;
    let mut b = [0u8; 8];
    assert_eq!(u(0, b"1", ALL, b"%d%", &[a(&mut r)]), None);
    assert_eq!(u(0, b"1", ALL, b"%d%l", &[a(&mut r)]), None);
    assert_eq!(u(0, b"ab", ALL, b"%[ab", &[a(&mut b)]), None);
    assert_eq!(u(0, b"ab", ALL, b"%[]", &[a(&mut b)]), None);
    // narrow bytes above 0x7f outside the "C" LC_CTYPE: nothing stored before the decline
    r = 7;
    let o = ScanOpts::ucrtbase(0, b'.', false);
    assert_eq!(
        call(b"5 \xa0x", ALL, b"%d%s", &[a(&mut r), a(&mut b)], o),
        None
    );
    assert_eq!(r, 7);
    // ...but served where no white-space test reaches them
    assert_eq!(call(b"5\xa0", ALL, b"%d", &[a(&mut r)], o), Some(1));
    assert_eq!(r, 5);
}

#[test]
fn locale_decimal_point() {
    let (mut x, mut y) = (0f64, 0f64);
    let o = ScanOpts::ucrtbase(0, b',', true);
    assert_eq!(
        call(b"3,25 1.5", ALL, b"%lf %lf", &[a(&mut x), a(&mut y)], o),
        Some(2)
    );
    assert_eq!((x, y), (3.25, 1.0));
}

#[test]
fn bounded_input_and_widths() {
    // a width that ends a float leaves nch at EOF: the next conversion reads nothing
    let (mut d, mut r) = (0f64, 9i32);
    assert_eq!(
        u(0, b"1.2345 7", ALL, b"%3lf%d", &[a(&mut d), a(&mut r)]),
        Some(1)
    );
    assert_eq!((d, r), (1.2, 9));
    // the length bounds integers, strings and floats alike
    assert_eq!(u(0, b"12345", 3, b"%d", &[a(&mut r)]), Some(1));
    assert_eq!(r, 123);
    let mut b = [0u8; 8];
    assert_eq!(u(0, b"abcdef", 2, b"%s", &[a(&mut b)]), Some(1));
    assert_eq!(cstr(&b), b"ab");
    assert_eq!(u(0, b"1.25", 3, b"%lf", &[a(&mut d)]), Some(1));
    assert_eq!(d, 1.2);
    assert_eq!(u(0, b"abc", 0, b"%s", &[a(&mut b)]), Some(-1));
}

/// A secure form's `%s`, `%c` or `%[` with a buffer size of 0 is declined before anything is
/// stored, also the conversions before it (Wine writes one unit, native UCRT calls the
/// handler without writing).
#[test]
fn secure_zero_size_declined() {
    for f in [&b"%d %s"[..], b"%d %c", b"%d %[a-z]"] {
        let mut i = 7i32;
        let mut b = [0x55u8; 4];
        assert_eq!(m(true, b"12 ab", f, &[a(&mut i), a(&mut b), 0]), None);
        assert_eq!(
            u(SECURECRT, b"12 ab", ALL, f, &[a(&mut i), a(&mut b), 0]),
            None
        );
        assert_eq!((i, b), (7, [0x55; 4]), "{:?}", String::from_utf8_lossy(f));
        assert_eq!(m(true, b"12 ab", f, &[a(&mut i), a(&mut b), 4]), Some(2));
        assert_eq!(i, 12);
    }
    let mut b = [0x55u8; 4];
    assert_eq!(m(true, b"ab", b"%*s", &[]), Some(0));
    assert_eq!(m(false, b"ab", b"%s", &[a(&mut b)]), Some(1));
}
