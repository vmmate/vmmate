// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! vmmate-crt against Wine's ucrtbase.dll and msvcrt.dll (see oracle/mod.rs for the switches).

mod oracle;

use oracle::{Diffs, Rng, hex, hex16, iters, oracle};
use vmmate_crt::num;

/// A random number-like string: the grammar's pieces in random order and amounts.
fn number_text(r: &mut Rng) -> Vec<u8> {
    let mut s = Vec::new();
    match r.below(6) {
        0 => {
            let v = f64::from_bits(r.next());
            let t = match r.below(4) {
                0 => format!("{v:e}"),
                1 => format!("{v:.25e}"),
                2 => format!("{v}"),
                _ => format!("{:.17e}", v),
            };
            s.extend_from_slice(t.as_bytes());
            if r.below(3) == 0 {
                s.extend_from_slice(r.pick(&[&b"1"[..], b"5", b"49999", b"50001", b"x", b"e"]));
            }
            return s;
        }
        1 => {
            let v = (r.next() >> r.below(64)) as f64 * 10f64.powi(r.below(40) as i32 - 20);
            s.extend_from_slice(format!("{v}").as_bytes());
            return s;
        }
        _ => {}
    }
    let pieces: &[&[u8]] = &[
        b" ",
        b"\t",
        b"-",
        b"+",
        b"0",
        b"00",
        b"1",
        b"9",
        b"12345678901234567890",
        b".",
        b",",
        b"e",
        b"E",
        b"d",
        b"D",
        b"p",
        b"P",
        b"x",
        b"X",
        b"0x",
        b"0X",
        b"inf",
        b"INF",
        b"infinity",
        b"infin",
        b"nan",
        b"NaN",
        b"in",
        b"n",
        b"a",
        b"f",
        b"F",
        b"8",
        b"\xff",
        b"\xa0",
        b"e-",
        b"e+",
        b"308",
        b"324",
        b"999999999",
        b"\x0b",
        b"g",
    ];
    for _ in 0..1 + r.below(8) {
        s.extend_from_slice(r.pick(pieces));
        if r.below(20) == 0 {
            let n = r.below(900) as usize;
            for _ in 0..n {
                s.push(b'0' + r.below(10) as u8);
            }
        }
    }
    s
}

#[test]
fn strtod_family() {
    let Some(mut o) = oracle("strtod_family") else {
        return;
    };
    let mut r = Rng::new(1);
    let mut d = Diffs::default();
    let n = iters();
    for i in 0..n {
        let mut text = number_text(&mut r);
        text.retain(|&b| b != 0);
        let ucrt = i % 2 == 0;
        let wide = i % 3 == 0;
        let fl = ucrt && i % 5 == 0;
        let (cmd, arg) = if wide {
            let w: Vec<u16> = text.iter().map(|&b| u16::from(b)).collect();
            (if fl { "wcstof" } else { "wcstod" }, hex16(&w))
        } else {
            (if fl { "strtof" } else { "strtod" }, hex(&text))
        };
        let line = format!("{cmd} {} {arg}", if ucrt { 'u' } else { 'm' });
        let wine = o.ask(&line);
        let w16: Vec<u16> = text.iter().map(|&b| u16::from(b)).chain([0]).collect();
        let mut z = text.clone();
        z.push(0);
        // SAFETY: NUL-terminated strings.
        let ours = unsafe {
            if fl {
                let p = if wide {
                    num::strtof(w16.as_ptr(), b'.', || true)
                } else {
                    num::strtof(z.as_ptr(), b'.', || true)
                };
                p.map(|p| (format!("{:08x}", p.value.to_bits()), p.end, p.err))
            } else {
                let p = if wide {
                    num::strtod(w16.as_ptr(), b'.', ucrt, || true)
                } else {
                    num::strtod(z.as_ptr(), b'.', ucrt, || true)
                };
                p.map(|p| (format!("{:016x}", p.value.to_bits()), p.end, p.err))
            }
        };
        let Some((bits, end, err)) = ours else {
            d.known("declined");
            continue;
        };
        // msvcrt.dll's narrow strtod clears errno first
        let errno = if (!ucrt && !wide) || err != 0 {
            err
        } else {
            12345
        };
        let mine = format!("{bits} {end} {errno}");
        if mine != wine {
            d.add(format!(
                "{line}  {:?}: wine {wine} ours {mine}",
                String::from_utf8_lossy(&text)
            ));
        }
    }
    d.finish("strtod_family", n);
}

/// (name, wide, signed 64-bit core, the export's clamp)
#[derive(Clone, Copy)]
enum Clamp {
    None,
    Long,
    ULong,
    Int,
    MsvcrtAtoi,
}

#[test]
fn strtol_family() {
    let Some(mut o) = oracle("strtol_family") else {
        return;
    };
    let fns: &[(&str, bool, bool, Clamp, bool)] = &[
        ("strtol", false, true, Clamp::Long, true),
        ("strtoul", false, true, Clamp::ULong, true),
        ("_strtoi64", false, true, Clamp::None, true),
        ("_strtoui64", false, false, Clamp::None, true),
        ("wcstol", true, true, Clamp::Long, true),
        ("wcstoul", true, true, Clamp::ULong, true),
        ("_wcstoi64", true, true, Clamp::None, true),
        ("_wcstoui64", true, false, Clamp::None, true),
        ("atoi", false, true, Clamp::Int, false),
        ("atol", false, true, Clamp::Long, false),
        ("_atoi64", false, true, Clamp::None, false),
        ("_wtoi", true, true, Clamp::Int, false),
    ];
    let mut r = Rng::new(2);
    let mut d = Diffs::default();
    let pieces: &[&[u8]] = &[
        b" ",
        b"\t",
        b"-",
        b"+",
        b"0",
        b"0x",
        b"0X",
        b"1",
        b"7",
        b"8",
        b"9",
        b"a",
        b"f",
        b"g",
        b"z",
        b"Z",
        b"I",
        b"i",
        b"x",
        b"2147483647",
        b"2147483648",
        b"4294967295",
        b"4294967296",
        b"9223372036854775807",
        b"9223372036854775808",
        b"18446744073709551615",
        b"18446744073709551616",
        b"\xff",
        b"\xa0",
        b".",
    ];
    let n = iters();
    for i in 0..n {
        let mut text = Vec::new();
        for _ in 0..1 + r.below(5) {
            text.extend_from_slice(r.pick(pieces));
        }
        let ucrt = i % 2 == 0;
        let &(name, wide, signed, clamp, has_base) = r.pick(fns);
        let base = if has_base {
            *r.pick(&[0u32, 0, 10, 16, 8, 2, 36, 7, 1, 37])
        } else {
            10
        };
        let w16: Vec<u16> = text.iter().map(|&b| u16::from(b)).chain([0]).collect();
        let arg = if wide {
            hex16(&w16[..w16.len() - 1])
        } else {
            hex(&text)
        };
        let line = format!("int {} {name} {base} {arg}", if ucrt { 'u' } else { 'm' });
        if base == 1 || base > 36 {
            d.known("invalid base: the invalid-parameter handler (face; Wine's default ends the process)");
            continue;
        }
        let wine = o.ask(&line);
        let mut z = text.clone();
        z.push(0);
        let clamp = match clamp {
            Clamp::Int if !ucrt && !wide => Clamp::MsvcrtAtoi,
            Clamp::Long if !ucrt && name == "atol" => Clamp::MsvcrtAtoi,
            c => c,
        };
        // SAFETY: NUL-terminated strings.
        let ours = unsafe {
            if let Clamp::MsvcrtAtoi = clamp {
                num::atoi_wrapping(z.as_ptr(), || true, false).map(|v| (v, 0, 0))
            } else {
                let p = if wide {
                    num::strtoi(w16.as_ptr(), base, signed, || true)
                } else {
                    num::strtoi(z.as_ptr(), base, signed, || true)
                };
                p.map(|p| match clamp {
                    Clamp::None => (p.value, p.end, p.err),
                    Clamp::Long | Clamp::ULong => {
                        let c = num::clamp_long(p, matches!(clamp, Clamp::ULong));
                        (u64::from(c.value), c.end, c.err)
                    }
                    _ => {
                        let v = p.value as i64;
                        if v > i64::from(i32::MAX) {
                            (i32::MAX as u32 as u64, p.end, num::ERANGE)
                        } else if v < i64::from(i32::MIN) {
                            (i32::MIN as u32 as u64, p.end, num::ERANGE)
                        } else {
                            (u64::from(v as i32 as u32), p.end, p.err)
                        }
                    }
                })
            }
        };
        let Some((v, end, err)) = ours else {
            d.known("declined");
            continue;
        };
        let end = if has_base { end } else { 0 };
        let mine = format!("{v:016x} {end} {}", if err != 0 { err } else { 12345 });
        if mine != wine {
            d.add(format!(
                "{line}  {:?}: wine {wine} ours {mine}",
                String::from_utf8_lossy(&text)
            ));
        }
    }
    d.finish("strtol_family", n);
}

#[test]
fn qsort_calls() {
    let Some(mut o) = oracle("qsort_calls") else {
        return;
    };
    let mut r = Rng::new(3);
    let mut d = Diffs::default();
    let n = iters() / 10;
    for _ in 0..n {
        let size = *r.pick(&[1usize, 2, 4, 8, 12, 16, 3]);
        let cnt = *r.pick(&[2usize, 3, 7, 8, 9, 15, 16, 17, 50, 200, 1000]);
        let mode = r.below(2) as i32;
        let spread = 1 + r.below(256);
        let mut v: Vec<u8> = (0..cnt * size).map(|_| r.below(spread) as u8).collect();
        let line = format!("qsort u {size} {mode} {}", hex(&v));
        let wine = o.ask(&line);
        let base = v.as_mut_ptr() as usize;
        let (mut calls, mut h) = (0u64, 0xcbf2_9ce4_8422_2325u64);
        // SAFETY: cnt elements of size bytes.
        unsafe {
            vmmate_crt::sort::sort(v.as_mut_ptr(), cnt, size, |a, b| {
                let (ia, ib) = ((a as usize - base) / size, (b as usize - base) / size);
                calls += 1;
                h = (h ^ (ia as u64 * 1_000_003 + ib as u64)).wrapping_mul(0x0100_0000_01b3);
                if mode == 0 {
                    i32::from(*a) - i32::from(*b)
                } else {
                    let (a, b) = (
                        std::slice::from_raw_parts(a, size),
                        std::slice::from_raw_parts(b, size),
                    );
                    match a.cmp(b) {
                        std::cmp::Ordering::Less => -1,
                        std::cmp::Ordering::Equal => 0,
                        std::cmp::Ordering::Greater => 1,
                    }
                }
            })
        };
        let mine = format!("{} {calls} {h:016x}", hex(&v));
        let wine_cmp: Vec<&str> = wine.split(' ').collect();
        let mine_cmp: Vec<&str> = mine.split(' ').collect();
        // Wine's memcmp may answer any sign magnitude; only the order and calls are compared
        if wine_cmp != mine_cmp {
            d.add(format!(
                "size {size} n {cnt} mode {mode}: wine {} ours {}",
                &wine[wine.len().saturating_sub(40)..],
                &mine[mine.len().saturating_sub(40)..]
            ));
        }
    }
    d.finish("qsort_calls", n);
}

/// vmmate's DLLs (crtoracle's U, M) against Wine's (u, m) on the same requests: the exports end
/// to end (dispatch, the switch, errno and locale reads in the face, declines to *_wine.dll).
/// Needs `VMMATE_ORACLE_DLLS` (a directory with vmmate_ucrtbase.dll / vmmate_msvcrt.dll built for
/// x86_64-pc-windows-gnu).
#[test]
fn faces_vs_wine() {
    if !oracle::have_faces() {
        println!("SKIP wine_oracle faces_vs_wine: VMMATE_ORACLE_DLLS not set");
        return;
    }
    let Some(mut o) = oracle("faces_vs_wine") else {
        return;
    };
    let mut r = Rng::new(4);
    let mut d = Diffs::default();
    let n = iters();
    let ints = [
        "strtol",
        "strtoul",
        "_strtoi64",
        "_strtoui64",
        "wcstol",
        "wcstoul",
        "_wcstoi64",
        "_wcstoui64",
        "atoi",
        "atol",
        "_atoi64",
        "_wtoi",
        "_wtol",
        "_wtoi64",
    ];
    let ucrt_ints = [
        "strtoll", "strtoull", "wcstoll", "wcstoull", "atoll", "_wtoll",
    ];
    for i in 0..n {
        let ucrt = i % 2 == 0;
        let (w, ours) = if ucrt { ('u', 'U') } else { ('m', 'M') };
        let mut text = number_text(&mut r);
        text.retain(|&b| b != 0);
        let w16: Vec<u16> = text.iter().map(|&b| u16::from(b)).collect();
        let req = match r.below(6) {
            0 => format!("strtod {{}} {}", hex(&text)),
            1 => format!("wcstod {{}} {}", hex16(&w16)),
            2 if ucrt => format!(
                "{} {{}} {}",
                if i % 4 == 0 { "strtof" } else { "wcstof" },
                if i % 4 == 0 { hex(&text) } else { hex16(&w16) }
            ),
            3 | 4 => {
                let f = if ucrt && r.below(4) == 0 {
                    *r.pick(&ucrt_ints)
                } else {
                    *r.pick(&ints)
                };
                let base = *r.pick(&[0u32, 10, 16, 8, 2, 36]);
                let wide = f.starts_with('w') || f.starts_with("_w");
                format!(
                    "int {{}} {f} {base} {}",
                    if wide { hex16(&w16) } else { hex(&text) }
                )
            }
            _ => {
                let size = *r.pick(&[1usize, 4, 8, 12]);
                let cnt = *r.pick(&[2usize, 9, 33, 100]);
                let v: Vec<u8> = (0..cnt * size).map(|_| r.below(4) as u8).collect();
                format!("qsort {{}} {size} {} {}", r.below(2), hex(&v))
            }
        };
        let a = o.ask(&req.replace("{}", &w.to_string()));
        let b = o.ask(&req.replace("{}", &ours.to_string()));
        if a != b {
            d.add(format!("{req} [{w}]: wine {a} ours {b}"));
        }
    }
    d.finish("faces_vs_wine", n);
}

/// printf's `_l` forms with a `_create_locale` object (we serve their floating point from
/// the object's decimal point): vmmate's DLLs against Wine's.
#[test]
fn printf_l_faces() {
    if !oracle::have_faces() {
        println!("SKIP wine_oracle printf_l_faces: VMMATE_ORACLE_DLLS not set");
        return;
    }
    let Some(mut o) = oracle("printf_l_faces") else {
        return;
    };
    let mut r = Rng::new(5);
    let mut d = Diffs::default();
    let n = iters() / 10;
    let fmts = [
        "%f",
        "%e",
        "%g",
        "%.3f|%10.2e",
        "%a",
        "%#g %G",
        "%.0f",
        "x%5.1fy",
        "%d %f %s",
    ];
    let locs = [
        "German",
        "French_France.1252",
        "C",
        "English_United States.1252",
        "-",
    ];
    for i in 0..n {
        let ucrt = i % 2 == 0;
        let (w, ours) = if ucrt { ('u', 'U') } else { ('m', 'M') };
        let f = *r.pick(&fmts);
        let loc = *r.pick(&locs);
        let mut args = Vec::new();
        for _ in 0..4 {
            let v = match r.below(3) {
                0 => f64::from_bits(r.next()),
                1 => (r.next() % 100000) as f64 / 7.0,
                _ => -(r.below(1000) as f64) * 1e-3,
            };
            args.push(v.to_bits());
        }
        if f.starts_with("%d") {
            continue;
        }
        let req = format!(
            "sprintf_l {{}} {loc} {} {}",
            hex(f.as_bytes()),
            hex(&oracle::va(f.as_bytes(), &args))
        );
        let a = o.ask(&req.replace("{}", &w.to_string()));
        let b = o.ask(&req.replace("{}", &ours.to_string()));
        if a != b {
            if !ucrt && seventeen_digits(&a, &b) {
                d.known("msvcrt 17 significant digits (Windows; Wine's tests mark it todo)");
            } else {
                d.add(format!("{req} [{w}]: wine {a} ours {b}"));
            }
        }
    }
    d.finish("printf_l_faces", n);
}

/// The `_s` printf forms we serve (`_vsn[w]printf_s`, `__stdio_common_vsn[w]printf_s`):
/// vmmate's DLLs against Wine's, return value, errno and the buffer past its end. ucrtbase
/// never gets a `count` above the buffer that could overflow (its `ERANGE` handler ends the
/// oracle); msvcrt.dll's default handler only logs, so it gets those too.
#[test]
fn printf_s_faces() {
    if !oracle::have_faces() {
        println!("SKIP wine_oracle printf_s_faces: VMMATE_ORACLE_DLLS not set");
        return;
    }
    let Some(mut o) = oracle("printf_s_faces") else {
        return;
    };
    let mut r = Rng::new(12);
    let mut d = Diffs::default();
    let n = iters() / 4;
    let fmts = [
        "abc", "%d", "%5d|%-3x", "%s", "%10s", "%f", "%.3e", "%g %g", "x%cy", "%%%d%%", "%08.3f",
        "%I64d", "%p", "",
    ];
    for i in 0..n {
        let ucrt = i % 2 == 0;
        let (w, ours) = if ucrt { ('u', 'U') } else { ('m', 'M') };
        let wide = r.below(2);
        let f = *r.pick(&fmts);
        let size = 1 + r.below(24);
        let count = match r.below(4) {
            0 => "-".to_string(),
            1 if !ucrt => (size + 1 + r.below(10)).to_string(),
            _ => r.below(size + 1).to_string(),
        };
        let mut args = Vec::new();
        for k in 0..4 {
            let v: u64 = match (f.contains('s'), k, r.below(3)) {
                (true, _, _) => 0,
                (_, _, 0) => ((r.next() % 100000) as f64).to_bits(),
                (_, _, 1) => r.next() % 1_000_000,
                _ => (-(r.below(1000) as f64) * 1e-3).to_bits(),
            };
            args.push(v);
        }
        let req = format!(
            "snprintf_s {{}} {wide} {size} {count} {} {}",
            hex(f.as_bytes()),
            hex(&oracle::va(f.as_bytes(), &args))
        );
        let a = o.ask(&req.replace("{}", &w.to_string()));
        let b = o.ask(&req.replace("{}", &ours.to_string()));
        if a != b {
            d.add(format!("{req} [{w}] {f:?}: wine {a} ours {b}"));
        }
    }
    d.finish("printf_s_faces", n);
}

/// An app comparator that unwinds out of qsort, qsort_s or bsearch_s (a C++ exception, or longjmp, an
/// SEH unwind on x64) must pass through vmmate's DLLs as it does through Wine's C:
/// the exports stay `extern "C"` because under this workspace's panic=abort a `C-unwind` frame turns a
/// foreign unwind into an abort ("panic in a function that cannot unwind"), measured 2026-11-04.
#[test]
fn comparator_unwind() {
    if !oracle::have_faces() {
        println!("SKIP wine_oracle comparator_unwind: VMMATE_ORACLE_DLLS not set");
        return;
    }
    let Some(mut o) = oracle("comparator_unwind") else {
        return;
    };
    for w in ['u', 'm', 'U', 'M'] {
        assert_eq!(
            o.ask(&format!("qsortjmp {w}")),
            "jumped 5",
            "longjmp out of qsort [{w}]"
        );
    }
    if oracle::arch() == "i686" {
        // i386: MSVC C++ exceptions are SEH on the fs:[0] frame chain (mingw's i686 g++ uses DWARF-2
        // EH, which cannot unwind through any C frame without unwind tables, Wine's own included)
        for w in ['u', 'm', 'U', 'M'] {
            for (f, n) in [("qsort", 5), ("qsort_s", 3), ("bsearch_s", 3)] {
                assert_eq!(
                    o.ask(&format!("seh {w} {f}")),
                    format!("caught {n}"),
                    "SEH out of {f} [{w}]"
                );
            }
        }
        return;
    }
    drop(o);
    let Some(exe) = oracle::cxx_exe("crtthrow") else {
        println!("SKIP wine_oracle comparator_unwind (C++): x86_64-w64-mingw32-g++ needed");
        return;
    };
    let run = |dll: &str| oracle::run_exe(&exe, &[dll]);
    for (wine, ours) in [
        ("ucrtbase.dll", "vmmate_ucrtbase.dll"),
        ("msvcrt.dll", "vmmate_msvcrt.dll"),
    ] {
        let a = run(wine);
        assert!(
            a.contains("qsort caught 42") && a.contains("bsearch_s caught 42"),
            "{wine}: {a}"
        );
        assert_eq!(run(ours), a, "{ours} vs {wine}");
    }
}

/// Fixed strtod corpus: halfway and boundary cases the random family rarely hits,
/// through both DLLs, narrow and wide. The long strings put the deciding nonzero digit past the
/// 800th significant digit.
#[test]
fn strtod_corpus() {
    let Some(mut o) = oracle("strtod_corpus") else {
        return;
    };
    // decimal digits of 5^n (most significant first)
    let pow5 = |n: usize| {
        let mut d = vec![1u8];
        for _ in 0..n {
            let mut carry = 0u8;
            for x in d.iter_mut().rev() {
                let v = *x * 5 + carry;
                *x = v % 10;
                carry = v / 10;
            }
            if carry > 0 {
                d.insert(0, carry);
            }
        }
        d.iter().map(|&x| (b'0' + x) as char).collect::<String>()
    };
    // 2^-1075 = 5^1075 * 10^-1075 (half the smallest denormal) and 1 + 2^-53 (halfway above 1)
    let half_denorm = pow5(1075);
    let half_denorm = format!(
        "{}.{}e{}",
        &half_denorm[..1],
        &half_denorm[1..],
        -1075 + half_denorm.len() as i32 - 1
    );
    let half_one = {
        let digits = pow5(53);
        format!("1.{}{}", "0".repeat(53 - digits.len()), digits)
    };
    let pad = |s: &str, nz: bool| {
        let (m, e) = s.split_once('e').map_or((s, None), |(m, e)| (m, Some(e)));
        let mut m = m.to_string();
        let digits = m.chars().filter(char::is_ascii_digit).count();
        m.push_str(&"0".repeat(810usize.saturating_sub(digits)));
        if nz {
            m.push('1');
        }
        e.map_or(m.clone(), |e| format!("{m}e{e}"))
    };
    let mut corpus: Vec<String> = [
        "9007199254740993",
        "9007199254740992.5",
        "9007199254740994.9999999999",
        "2.2250738585072011e-308",
        "2.2250738585072012e-308",
        "2.2250738585072014e-308",
        "4.9406564584124654e-324",
        "2.4703282292062327e-324",
        "2.4703282292062328e-324",
        "1e23",
        "8.98846567431158e307",
        "1.7976931348623157e308",
        "1.7976931348623158e308",
        "1.7976931348623159e308",
        "179769313486231580793728971405301e276",
        "0.1",
        "3.4028235677973366e38",
        "1.401298464324817e-45",
        "7.006492321624085e-46",
        "-0",
        "0e999999",
        "1e-400",
        "1e400",
        "123456789012345678901234567890e-30",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    for s in [&half_denorm, &half_one] {
        corpus.push(s.clone());
        corpus.push(pad(s, false));
        corpus.push(pad(s, true));
    }
    let mut d = Diffs::default();
    let mut n = 0;
    for text in &corpus {
        let text = text.as_bytes();
        for ucrt in [true, false] {
            for wide in [false, true] {
                for fl in [false, true] {
                    if fl && !ucrt {
                        continue;
                    }
                    n += 1;
                    let (cmd, arg) = if wide {
                        let w: Vec<u16> = text.iter().map(|&b| u16::from(b)).collect();
                        (if fl { "wcstof" } else { "wcstod" }, hex16(&w))
                    } else {
                        (if fl { "strtof" } else { "strtod" }, hex(text))
                    };
                    let line = format!("{cmd} {} {arg}", if ucrt { 'u' } else { 'm' });
                    let wine = o.ask(&line);
                    let w16: Vec<u16> = text.iter().map(|&b| u16::from(b)).chain([0]).collect();
                    let z: Vec<u8> = text.iter().copied().chain([0]).collect();
                    // SAFETY: NUL-terminated strings.
                    let ours = unsafe {
                        if fl {
                            let p = if wide {
                                num::strtof(w16.as_ptr(), b'.', || true)
                            } else {
                                num::strtof(z.as_ptr(), b'.', || true)
                            };
                            p.map(|p| (format!("{:08x}", p.value.to_bits()), p.end, p.err))
                        } else {
                            let p = if wide {
                                num::strtod(w16.as_ptr(), b'.', ucrt, || true)
                            } else {
                                num::strtod(z.as_ptr(), b'.', ucrt, || true)
                            };
                            p.map(|p| (format!("{:016x}", p.value.to_bits()), p.end, p.err))
                        }
                    };
                    let Some((bits, end, err)) = ours else {
                        d.add(format!("{line}: declined"));
                        continue;
                    };
                    let errno = if (!ucrt && !wide) || err != 0 {
                        err
                    } else {
                        12345
                    };
                    let mine = format!("{bits} {end} {errno}");
                    if mine != wine {
                        let t = String::from_utf8_lossy(text);
                        d.add(format!(
                            "{cmd} {ucrt} {:.60}..({} chars): wine {wine} ours {mine}",
                            t,
                            t.len()
                        ));
                    }
                }
            }
        }
    }
    d.finish("strtod_corpus", n);
}

/// Wine prints every exact digit of a large msvcrt.dll float; ours (Windows) prints 17
/// significant digits, rounded half up, then zeros. True when that is the only difference: the
/// same text outside one digit run, and in it Wine's digits rounded to 17 significant digits
/// are ours.
fn seventeen_digits(wine: &str, ours: &str) -> bool {
    let (Some((rw, hw)), Some((ro, ho))) = (wine.split_once(' '), ours.split_once(' ')) else {
        return false;
    };
    let (w, o) = (oracle::unhex(hw), oracle::unhex(ho));
    if rw != ro || w.len() != o.len() {
        return false;
    }
    let Some(p) = (0..w.len()).find(|&i| w[i] != o[i]) else {
        return true;
    };
    let num = |c: u8| c.is_ascii_digit() || c == b'.' || c == b',';
    let (mut start, mut end) = (p, p);
    while start > 0 && num(w[start - 1]) {
        start -= 1;
    }
    while end < w.len() && num(w[end]) && num(o[end]) {
        end += 1;
    }
    if w[end..] != o[end..] {
        return false;
    }
    let pos: Vec<usize> = (start..end).filter(|&i| w[i].is_ascii_digit()).collect();
    let Some(first) = pos.iter().position(|&i| w[i] != b'0') else {
        return false;
    };
    if pos.len() - first <= 17 {
        return false;
    }
    let mut digits: Vec<u8> = pos.iter().map(|&i| w[i] - b'0').collect();
    let cut = first + 17;
    let up = digits[cut] >= 5;
    for d in &mut digits[cut..] {
        *d = 0;
    }
    if up {
        let mut k = cut;
        loop {
            if k == 0 {
                return false;
            }
            k -= 1;
            if digits[k] == 9 {
                digits[k] = 0;
            } else {
                digits[k] += 1;
                break;
            }
        }
    }
    pos.iter().zip(&digits).all(|(&i, &d)| o[i] == b'0' + d)
}

/// `_strtod_l` / `_strtol_l` with locale objects (another decimal point; LC_CTYPE outside "C",
/// where bytes outside ASCII decline): vmmate's DLLs against Wine's.
#[test]
fn strto_l_faces() {
    if !oracle::have_faces() {
        println!("SKIP wine_oracle strto_l_faces: VMMATE_ORACLE_DLLS not set");
        return;
    }
    let Some(mut o) = oracle("strto_l_faces") else {
        return;
    };
    let mut r = Rng::new(6);
    let mut d = Diffs::default();
    let n = iters() / 4;
    let locs = [
        "German",
        "French_France.1252",
        "C",
        "English_United States.1252",
        "Japanese_Japan.932",
        "Greek",
        "Turkish",
    ];
    for i in 0..n {
        let ucrt = i % 2 == 0;
        let (w, ours) = if ucrt { ('u', 'U') } else { ('m', 'M') };
        let loc = *r.pick(&locs);
        let mut text = number_text(&mut r);
        text.retain(|&b| b != 0);
        if r.below(3) == 0 {
            for b in &mut text {
                if *b == b'.' {
                    *b = b',';
                }
            }
        }
        let req = if r.below(3) == 0 {
            format!(
                "strtol_l {{}} {loc} {} {}",
                r.pick(&[0, 10, 16, 36]),
                hex(&text)
            )
        } else {
            format!("strtod_l {{}} {loc} {}", hex(&text))
        };
        let a = o.ask(&req.replace("{}", &w.to_string()));
        let b = o.ask(&req.replace("{}", &ours.to_string()));
        if a != b {
            d.add(format!(
                "{req} [{w}] {:?}: wine {a} ours {b}",
                String::from_utf8_lossy(&text)
            ));
        }
    }
    d.finish("strto_l_faces", n);
}

/// The `threadlocinfo` offsets vmmate-crt reads (`lconv`,
/// `lc_handle`; crt2.rs `lconv_offset`, lib.rs `lc_handle_offset`) against Wine's own
/// `_create_locale` objects, per face and arch: "C" has '.' and LC_CTYPE handle 0, German ','
/// and a non-zero handle.
#[test]
fn lconv_offsets() {
    let Some(mut o) = oracle("lconv_offsets") else {
        return;
    };
    let i686 = oracle::arch() == "i686";
    for (w, lconv, handle) in [
        (
            'u',
            if i686 { 192 } else { 312 },
            if i686 { 20 } else { 24 },
        ),
        ('m', if i686 { 188 } else { 296 }, 12),
    ] {
        let c = o.ask(&format!("lconv {w} C {lconv} {handle}"));
        assert_eq!(c, "2e 0", "{w} C");
        let g = o.ask(&format!("lconv {w} German {lconv} {handle}"));
        let (dp, h) = g.split_once(' ').unwrap();
        assert_eq!(dp, "2c", "{w} German: {g}");
        assert_ne!(h, "0", "{w} German: {g}");
    }
}
