// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! vmmate-crt's time functions against Wine's ucrtbase.dll and msvcrt.dll (see oracle/mod.rs for
//! the switches): `strftime` / `wcsftime` with every byte the call leaves in the buffer,
//! `_gmtime64_s` and `_mkgmtime64`.
//!
//! Not sent: a ucrtbase `strftime` / `wcsftime` this crate declines. Its declines are Wine's
//! invalid-parameter checks, and ucrtbase's default handler raises a non-continuable exception
//! (dlls/msvcrt/errno.c `_invalid_parameter`, `_MSVCR_VER >= 80`), which would end the oracle.
//! msvcrt.dll's default handler only logs, so its declines are sent and must be Wine's EINVAL.
//!
//! Known class `wine9-gmtime64-range`: Linux Wine 9.0 rejects every time outside
//! 0..=`_MAX__TIME64_T` in both DLLs (dlls/msvcrt/time.c 9.0 `_gmtime64_s`: `*secs < 0 || *secs >
//! _MAX__TIME64_T`). Wine 11.0, the reference engine's base, gives ucrtbase.dll
//! -43200..=`_MAX__TIME64_T` + 1605600 (`MIN_GMTIME64_TIME` / `MAX_GMTIME64_TIME`; Windows 10 1909
//! and later per dlls/ucrtbase/tests/misc.c `test_gmtime64`), which this crate follows. Wine's
//! strftime code is the same in 9.0 and 11.0.

#![allow(clippy::unwrap_used, reason = "test harness")]

mod oracle;

use oracle::{Diffs, Rng, hex, hex16, iters, oracle};
use vmmate_crt::time::{self, MAX_TIME64, StrftimeResult, Tm};

/// A random strftime format: conversions (with and without `#`, every letter but `z`/`Z`, which
/// read the process time zone), literal text, and long runs that overflow the buffer.
fn ftime_format(r: &mut Rng) -> Vec<u8> {
    const CONV: &[u8] = b"aAbBcCdDeFgGhHIjmMnprRStTuUVwWxXyY%";
    let mut s = Vec::new();
    let most = if r.below(8) == 0 { 40 } else { 4 };
    for _ in 0..1 + r.below(most) {
        match r.below(10) {
            0 => s.extend_from_slice(r.pick(&[&b"x"[..], b" ", b"--", b"'", b"#", b"%"])),
            1 => {
                s.push(b'%');
                let c = if r.below(2) == 0 { b'a' } else { b'A' } + r.below(26) as u8;
                s.push(if c == b'z' || c == b'Z' { b'q' } else { c });
            }
            _ => {
                s.push(b'%');
                if r.below(4) == 0 {
                    s.push(b'#');
                }
                s.push(*r.pick(CONV));
            }
        }
    }
    s
}

/// Random `struct tm` fields: mostly in range, a sixth of them from the edges Wine checks.
fn ftime_tm(r: &mut Rng) -> Tm {
    const EDGE: &[i32] = &[
        -1, 0, 1, 6, 7, 9, 10, 11, 12, 13, 23, 24, 31, 32, 59, 60, 61, 365, 366, -1900, -1901,
        8099, 8100, 100_000,
    ];
    let f = |r: &mut Rng, lo: i32, hi: i32| {
        if r.below(6) == 0 {
            *r.pick(EDGE)
        } else {
            lo + r.below((hi - lo + 1) as u64) as i32
        }
    };
    let wide_year = r.below(3) == 0;
    Tm {
        tm_sec: f(r, 0, 60),
        tm_min: f(r, 0, 59),
        tm_hour: f(r, 0, 23),
        tm_mday: f(r, 1, 31),
        tm_mon: f(r, 0, 11),
        tm_year: if wide_year {
            f(r, -1900, 8099)
        } else {
            f(r, 60, 200)
        },
        tm_wday: f(r, 0, 6),
        tm_yday: f(r, 0, 365),
        tm_isdst: 0,
    }
}

fn tm_args(t: &Tm) -> String {
    format!(
        "{} {} {} {} {} {} {} {} {}",
        t.tm_year,
        t.tm_mon,
        t.tm_mday,
        t.tm_hour,
        t.tm_min,
        t.tm_sec,
        t.tm_wday,
        t.tm_yday,
        t.tm_isdst
    )
}

/// One face call into a `max + 1`-unit buffer prefilled like crtoracle's: the result and the
/// buffer as crtoracle prints it.
fn ours<C: vmmate_crt::fmt::Unit>(
    f: &[u8],
    max: usize,
    t: &Tm,
    ucrt: bool,
    show: fn(&[C]) -> String,
) -> (Option<StrftimeResult>, String) {
    let mut b = vec![C::trunc(0xaaaa); max + 1];
    let fz: Vec<C> = f.iter().map(|&c| C::of(c)).chain([C::of(0)]).collect();
    // SAFETY: max + 1 writable units and a NUL-terminated format.
    let r = unsafe { time::strftime(b.as_mut_ptr(), max, fz.as_ptr(), t, ucrt) };
    (r, show(&b))
}

#[test]
fn strftime_bytes() {
    let Some(mut o) = oracle("strftime_bytes") else {
        return;
    };
    let mut r = Rng::new(5);
    let mut d = Diffs::default();
    let n = iters();
    for i in 0..n {
        let ucrt = i % 2 == 0;
        let wide = r.below(2) == 0;
        let w = if ucrt { 'u' } else { 'm' };
        let f = ftime_format(&mut r);
        let t = ftime_tm(&mut r);
        let max = match r.below(4) {
            0 => 1 + r.below(40) as usize,
            1 => 1 + r.below(1000) as usize,
            _ => 256,
        };
        let (res, buf) = if wide {
            ours::<u16>(&f, max, &t, ucrt, hex16)
        } else {
            ours::<u8>(&f, max, &t, ucrt, hex)
        };
        let Some(res) = res.or(if ucrt {
            None
        } else {
            Some(StrftimeResult { ret: 0, errno: 22 })
        }) else {
            d.known("ucrt-decline-not-sent");
            continue;
        };
        let fhex = if wide {
            hex16(&f.iter().map(|&c| u16::from(c)).collect::<Vec<_>>())
        } else {
            hex(&f)
        };
        let cmd = if wide { "wcsftimen" } else { "strftimen" };
        let line = format!("{cmd} {w} {max} {fhex} {}", tm_args(&t));
        let wine = o.ask(&line);
        let errno = if res.errno != 0 { res.errno } else { 12345 };
        let declined = res.errno == 22;
        let mine = format!("{} {errno} {buf}", res.ret);
        let same = if declined {
            wine.starts_with("0 22 ")
        } else {
            wine == mine
        };
        if !same {
            d.add(format!(
                "{line}  {:?}: wine {wine} ours {mine}",
                String::from_utf8_lossy(&f)
            ));
        } else if declined {
            d.known("msvcrt-decline-is-wine-einval");
        } else {
            d.known(if res.errno == 0 {
                "same-bytes-ok"
            } else {
                "same-bytes-erange"
            });
        }
    }
    d.finish("strftime_bytes", n);
}

#[test]
fn gmtime64_s() {
    let Some(mut o) = oracle("gmtime64_s") else {
        return;
    };
    let mut r = Rng::new(6);
    let mut d = Diffs::default();
    let n = iters();
    for i in 0..n {
        let ucrt = i % 2 == 0;
        let w = if ucrt { 'u' } else { 'm' };
        let t = match r.below(4) {
            0 => *r.pick(&[
                -43_201,
                -43_200,
                -1,
                0,
                1,
                MAX_TIME64,
                MAX_TIME64 + 1,
                MAX_TIME64 + 46_800,
                MAX_TIME64 + 1_605_600,
                MAX_TIME64 + 1_605_601,
                i64::MIN,
                i64::MAX,
            ]),
            1 => r.below(100_000) as i64 - 50_000,
            _ => r.below(MAX_TIME64 as u64 + 1_700_000) as i64 - 50_000,
        };
        let g = time::gmtime64(t, ucrt);
        let (ret, g) = match g {
            Some(g) => ("0 12345", g),
            None => (
                "22 22",
                Tm {
                    tm_sec: -1,
                    tm_min: -1,
                    tm_hour: -1,
                    tm_mday: -1,
                    tm_mon: -1,
                    tm_year: -1,
                    tm_wday: -1,
                    tm_yday: -1,
                    tm_isdst: -1,
                },
            ),
        };
        let mine = format!("{ret} {}", tm_args(&g));
        let line = format!("gmtime {w} {t}");
        let wine = o.ask(&line);
        if wine != mine {
            if ucrt
                && ((-43_200..0).contains(&t)
                    || (MAX_TIME64 + 1..=MAX_TIME64 + 1_605_600).contains(&t))
                && wine.starts_with("22 22 ")
            {
                d.known("wine9-gmtime64-range");
            } else {
                d.add(format!("{line}: wine {wine} ours {mine}"));
            }
        }
    }
    d.finish("gmtime64_s", n);
}

#[test]
fn mkgmtime64() {
    let Some(mut o) = oracle("mkgmtime64") else {
        return;
    };
    let mut r = Rng::new(7);
    let mut d = Diffs::default();
    let n = iters();
    for i in 0..n {
        let w = if i % 2 == 0 { 'u' } else { 'm' };
        let v = |r: &mut Rng, lo: i64, hi: i64| (lo + r.below((hi - lo + 1) as u64) as i64) as i32;
        let mut t = Tm {
            tm_year: v(&mut r, 65, 1105),
            tm_mon: v(&mut r, -30, 30),
            tm_mday: v(&mut r, -40, 70),
            tm_hour: v(&mut r, -50, 50),
            tm_min: v(&mut r, -100, 100),
            tm_sec: v(&mut r, -100, 100),
            ..Tm::default()
        };
        match r.below(20) {
            0 => t.tm_mday = v(&mut r, -100_000_000, 100_000_000),
            1 => t.tm_hour = v(&mut r, -2_000_000, 2_000_000),
            2 => t.tm_mon = v(&mut r, -20_000, 20_000),
            _ => {}
        }
        let line = format!(
            "mkgmtime {w} {} {} {} {} {} {}",
            t.tm_year, t.tm_mon, t.tm_mday, t.tm_hour, t.tm_min, t.tm_sec
        );
        let before = t;
        let Some(ret) = time::mkgmtime64(&mut t) else {
            assert_eq!(t, before, "{line}: declined after writing");
            d.known("declined-not-compared");
            continue;
        };
        let mine = format!(
            "{ret} {} {} {} {} {} {} {} {} {}",
            if ret == -1 { 22 } else { 12345 },
            t.tm_year,
            t.tm_mon,
            t.tm_mday,
            t.tm_hour,
            t.tm_min,
            t.tm_sec,
            t.tm_wday,
            t.tm_yday
        );
        let wine = o.ask(&line);
        if wine != mine {
            d.add(format!("{line}: wine {wine} ours {mine}"));
        }
    }
    d.finish("mkgmtime64", n);
}

/// The served time exports of vmmate's DLLs (`VMMATE_CRT2=1`) against Wine's, in the "C"
/// locale and, for msvcrt.dll every other block of 1000 calls, in German (LC_TIME not "C":
/// declined to the face's Wine copy). ucrtbase.dll stays in "C": a German picture string fails
/// parameter checks the "C" classification passes (Wine's `strftime_format`), and ucrtbase's
/// default handler ends the oracle.
#[test]
fn time_faces() {
    if !oracle::have_faces() {
        println!("SKIP wine_oracle_time time_faces: VMMATE_ORACLE_DLLS not set");
        return;
    }
    let Some(mut o) = oracle("time_faces") else {
        return;
    };
    let mut r = Rng::new(8);
    let mut d = Diffs::default();
    let n = iters();
    for i in 0..n {
        if i % 1000 == 0 {
            let loc = if (i / 1000) % 2 == 0 { "C" } else { "German" };
            for w in ["m", "M"] {
                o.ask(&format!("setlocale {w} {loc}"));
            }
        }
        let ucrt = i % 2 == 0;
        let (w, face) = if ucrt { ('u', 'U') } else { ('m', 'M') };
        let line = match r.below(4) {
            0 | 1 => {
                let wide = r.below(2) == 0;
                let f = ftime_format(&mut r);
                let t = ftime_tm(&mut r);
                let max = if r.below(2) == 0 {
                    1 + r.below(40) as usize
                } else {
                    256
                };
                let res = if wide {
                    ours::<u16>(&f, max, &t, ucrt, hex16).0
                } else {
                    ours::<u8>(&f, max, &t, ucrt, hex).0
                };
                if ucrt && res.is_none() {
                    d.known("ucrt-decline-not-sent");
                    continue;
                }
                if wide {
                    let f16: Vec<u16> = f.iter().map(|&c| u16::from(c)).collect();
                    format!("wcsftimen {{}} {max} {} {}", hex16(&f16), tm_args(&t))
                } else {
                    format!("strftimen {{}} {max} {} {}", hex(&f), tm_args(&t))
                }
            }
            2 => {
                let t = r.below(MAX_TIME64 as u64 + 1_700_000) as i64 - 50_000;
                format!("gmtime {{}} {t}")
            }
            _ => {
                let v = |r: &mut Rng, lo: i64, hi: i64| lo + r.below((hi - lo + 1) as u64) as i64;
                format!(
                    "mkgmtime {{}} {} {} {} {} {} {}",
                    v(&mut r, 65, 1105),
                    v(&mut r, -30, 30),
                    v(&mut r, -40, 70),
                    v(&mut r, -50, 50),
                    v(&mut r, -100, 100),
                    v(&mut r, -100, 100)
                )
            }
        };
        let a = o.ask(&line.replace("{}", &w.to_string()));
        let b = o.ask(&line.replace("{}", &face.to_string()));
        if a == b {
            d.known("same");
        } else if ucrt && line.starts_with("gmtime") && a.starts_with("22 22 ") {
            d.known("wine9-gmtime64-range");
        } else {
            d.add(format!("{line} [{w}]: wine {a} ours {b}"));
        }
    }
    d.finish("time_faces", n);
}

/// msvcrt's `_mkgmtime` is `_mkgmtime32` on i386: a time past 2038-01-19 03:14:07
/// is -1 there and a 64-bit time on x86_64, in vmmate's msvcrt.dll as in Wine's.
#[test]
fn mkgmtime_pointer_sized() {
    if !oracle::have_faces() {
        println!("SKIP wine_oracle_time mkgmtime_pointer_sized: VMMATE_ORACLE_DLLS not set");
        return;
    }
    let Some(mut o) = oracle("mkgmtime_pointer_sized") else {
        return;
    };
    let i386 = oracle::arch() == "i686";
    for (tm, past_2038) in [
        ("140 0 1 0 0 0", true),
        ("138 0 19 3 14 8", true),
        ("138 0 19 3 14 7", false),
        ("100 5 15 12 0 0", false),
        ("69 11 31 23 59 59", false),
    ] {
        let wine = o.ask(&format!("mkgmtimep m {tm}"));
        let ours = o.ask(&format!("mkgmtimep M {tm}"));
        assert_eq!(ours, wine, "_mkgmtime {tm}");
        assert_eq!(
            wine.starts_with("-1 "),
            i386 && past_2038 || tm.starts_with("69 "),
            "_mkgmtime {tm}: {wine}"
        );
    }
}
