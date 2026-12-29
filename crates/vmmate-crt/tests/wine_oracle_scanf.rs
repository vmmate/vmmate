// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! vmmate-crt's scanf ([`vmmate_crt::scan`]) against Wine's own (see oracle/mod.rs for the
//! switches): crtoracle's `scanf` / `wscanf` commands, ucrtbase's
//! `__stdio_common_vs[w]scanf` with random options (secure included) and msvcrt.dll's
//! `sscanf` / `swscanf`, on random formats over random inputs. The return value, errno and every
//! byte of the eight 64-byte argument buffers are compared.
//!
//! Known class: `wine9-j`. The cloud oracle is Wine 9.0, vmmate ports Wine 11.0 (the engine's
//! base): 11.0 added the `j` size prefix (`git diff wine-9.0 wine-11.0 -- dlls/msvcrt/scanf.h`:
//! `case 'j': I64_prefix = 1`); Wine 9 reads `j` as the conversion character instead. Each such
//! case is confirmed by asking Wine 9 again with `I64` in place of `j`.

mod oracle;

use oracle::{Diffs, Rng, hex, hex16, iters, oracle, unhex};
use vmmate_crt::scan::{ScanOpts, vsscanf};

const TYPES: &[&str] = &[
    "d", "i", "x", "X", "o", "u", "p", "P", "e", "E", "f", "g", "G", "s", "S", "c", "C", "n", "%",
    "@", "a", ":", "t",
];
const PREFIXES: &[&str] = &[
    "", "", "", "h", "hh", "l", "ll", "L", "I64", "I32", "I", "z", "j", "w",
];
const SET: &[&str] = &[
    "a-c",
    "0-9",
    "-",
    "x",
    "z-a",
    " ",
    "^",
    "\u{e9}",
    "\u{ff}-\u{f0}",
    ".",
    "e",
    "\u{3000}",
];
const LIT: &[&str] = &[" ", ":", ",", "x", "-", "\t", "%%", "  ", "\u{e9}"];
const INPUT: &[&str] = &[
    "123",
    "-45",
    "+0x1f",
    "0x",
    "0X",
    "017",
    "1.5e3",
    "inf",
    "INFINITY",
    "nan",
    "1e+",
    "1e",
    ".",
    ",",
    " ",
    "\t\n",
    "abc",
    "zz",
    "\u{e9}",
    "\u{ff}",
    "-",
    "0",
    "99999999999999999999",
    ":",
    "x",
    "]",
    "^",
    "0.",
    "e5",
    "0x1p4",
    "1d2",
    "0x1.8p1",
    "0x1g",
    "\u{a0}",
    "\u{85}",
    "%",
];
const WIDE_INPUT: &[&str] = &[
    "\u{3000}", "\u{20ac}", "\u{1234}", "\u{2028}", "\u{ffff}", "\u{1680}",
];

/// A format of at most four conversions (eight argument slots even in the secure forms), each
/// one Wine reads without passing the format's NUL.
fn format(r: &mut Rng, wide: bool) -> Vec<u16> {
    let mut f = String::new();
    for _ in 0..1 + r.below(4) {
        if r.below(3) == 0 {
            f.push_str(r.pick(LIT));
        }
        f.push('%');
        if r.below(4) == 0 {
            f.push('*');
        }
        if r.below(3) == 0 {
            f.push_str(&(1 + r.below(12)).to_string());
        }
        f.push_str(r.pick(PREFIXES));
        if r.below(6) == 0 {
            let mut set = String::new();
            for _ in 0..1 + r.below(3) {
                let m = *r.pick(SET);
                if wide || m.chars().all(|c| (c as u32) < 0x100) {
                    set.push_str(m);
                }
            }
            if set.is_empty() || set == "^" {
                set.push('a');
            }
            f.push('[');
            f.push_str(&set);
            f.push(']');
        } else {
            f.push_str(r.pick(TYPES));
        }
    }
    let units: Vec<u16> = f.chars().map(|c| c as u32 as u16).collect();
    if wide {
        units
    } else {
        units.iter().map(|&c| c & 0xff).collect()
    }
}

/// An input under 30 units (no unbounded field overruns a 64-byte buffer, wide or narrow).
fn input(r: &mut Rng, wide: bool) -> Vec<u16> {
    let mut s: Vec<u16> = Vec::new();
    for _ in 0..r.below(6) {
        let p = if wide && r.below(5) == 0 {
            *r.pick(WIDE_INPUT)
        } else {
            *r.pick(INPUT)
        };
        s.extend(p.chars().map(|c| c as u32 as u16));
    }
    s.truncate(29);
    if !wide {
        for c in &mut s {
            *c &= 0xff;
        }
    }
    s.retain(|&c| c != 0);
    s
}

#[test]
fn scanf_vs_wine() {
    family("scanf_vs_wine", 7, None, b'.', true);
}

/// The same under German_Germany.1252, set in both DLLs: ',' is the decimal point and LC_CTYPE
/// is not "C" (narrow bytes above 0x7f that reach a white-space test are declined).
#[test]
fn scanf_locale_vs_wine() {
    family(
        "scanf_locale_vs_wine",
        8,
        Some("German_Germany.1252"),
        b',',
        false,
    );
}

/// The format has a pointer-sized conversion or prefix (`p`, `P`, `z`, `I` without 32/64).
fn pointer_sized(f: &[u16]) -> bool {
    f.iter().enumerate().any(|(i, &c)| match c {
        0x70 | 0x50 | 0x7a => true,
        0x49 => !matches!(f.get(i + 1), Some(0x33 | 0x36)),
        _ => false,
    })
}

fn family(name: &str, salt: u64, locale: Option<&str>, dp: u8, c_ctype: bool) {
    let Some(mut o) = oracle(name) else {
        return;
    };
    if let Some(l) = locale {
        for dll in ['u', 'm'] {
            assert_eq!(o.ask(&format!("setlocale {dll} {l}")), l);
        }
    }
    let mut r = Rng::new(salt);
    let mut d = Diffs::default();
    let n = iters();
    for i in 0..n {
        let wide = i % 2 == 1;
        let ucrt = i % 4 < 2;
        let opt = if ucrt { r.below(8) } else { 0 };
        let f = format(&mut r, wide);
        let inp = input(&mut r, wide);
        let ask = |o: &mut oracle::Oracle, f: &[u16]| {
            let line = if wide {
                format!(
                    "wscanf {} {opt:x} {} {}",
                    if ucrt { 'u' } else { 'm' },
                    hex16(f),
                    hex16(&inp)
                )
            } else {
                let fb: Vec<u8> = f.iter().map(|&c| c as u8).collect();
                let ib: Vec<u8> = inp.iter().map(|&c| c as u8).collect();
                format!(
                    "scanf {} {opt:x} {} {}",
                    if ucrt { 'u' } else { 'm' },
                    hex(&fb),
                    hex(&ib)
                )
            };
            (o.ask(&line), line)
        };
        let (wine, line) = ask(&mut o, &f);
        let mut bufs = [[0xaau8; 64]; 8];
        let args: Vec<u64> = bufs.iter_mut().map(|b| b.as_mut_ptr() as u64).collect();
        let opts = if ucrt {
            ScanOpts::ucrtbase(opt, dp, c_ctype)
        } else {
            ScanOpts::msvcrt(false, dp, c_ctype)
        };
        // SAFETY: NUL-terminated strings; eight 64-byte buffers, at most eight argument slots,
        // inputs under 30 units.
        let ret = unsafe {
            if wide {
                let fz: Vec<u16> = f.iter().copied().chain([0]).collect();
                let iz: Vec<u16> = inp.iter().copied().chain([0]).collect();
                vsscanf(
                    iz.as_ptr(),
                    usize::MAX,
                    fz.as_ptr(),
                    args.as_ptr().cast(),
                    opts,
                )
            } else {
                let fz: Vec<u8> = f.iter().map(|&c| c as u8).chain([0]).collect();
                let iz: Vec<u8> = inp.iter().map(|&c| c as u8).chain([0]).collect();
                vsscanf(
                    iz.as_ptr(),
                    usize::MAX,
                    fz.as_ptr(),
                    args.as_ptr().cast(),
                    opts,
                )
            }
        };
        let Some(ret) = ret else {
            d.known("declined");
            continue;
        };
        let mine = std::iter::once(format!("{ret} 12345"))
            .chain(bufs.iter().map(|b| hex(b)))
            .collect::<Vec<_>>()
            .join(" ");
        if mine == wine {
            continue;
        }
        // the generator writes 'j' only as a size prefix: Wine 9 with "I64" there (what 11.0's
        // 'j' sets, and nothing else) must give our answer
        if f.contains(&u16::from(b'j')) {
            let i64f: Vec<u16> = f
                .iter()
                .flat_map(|&c| {
                    if c == u16::from(b'j') {
                        vec![0x49, 0x36, 0x34]
                    } else {
                        vec![c]
                    }
                })
                .collect();
            if ask(&mut o, &i64f).0 == mine {
                d.known("wine9-j");
                continue;
            }
        }
        // i686 oracle: this family runs our scan on the 64-bit host, which stores 8 bytes for
        // %p, %z and %I where Wine's i386 copy stores 4 (scanf_faces compares our i686 DLL)
        if oracle::arch() == "i686" && pointer_sized(&f) {
            d.known("host 64-bit pointer-sized store (i686: see scanf_faces)");
            continue;
        }
        let w: Vec<&str> = wine.split(' ').collect();
        let m: Vec<&str> = mine.split(' ').collect();
        let k = (0..m.len().min(w.len()))
            .find(|&k| m[k] != w[k])
            .unwrap_or(0);
        let show = |s: Option<&&str>| match s {
            Some(s) if k >= 2 => format!("{:02x?}", &unhex(s)[..24]),
            Some(s) => s.to_string(),
            None => String::new(),
        };
        d.add(format!(
            "{line}  fmt {:?} in {:?}: field {k} wine {} ours {}",
            String::from_utf16_lossy(&f),
            String::from_utf16_lossy(&inp),
            show(w.get(k)),
            show(m.get(k)),
        ));
    }
    d.finish(name, n);
}

/// vmmate's ucrtbase.dll (`VMMATE_CRT2=1`) against Wine's, end to end through
/// `__stdio_common_vs[w]scanf`, in "C" and then German_Germany.1252 (set in Wine's DLL and in the
/// face's Wine copy).
#[test]
fn scanf_faces() {
    if !oracle::have_faces() {
        println!("SKIP wine_oracle_scanf scanf_faces: VMMATE_ORACLE_DLLS not set");
        return;
    }
    let Some(mut o) = oracle("scanf_faces") else {
        return;
    };
    let mut r = Rng::new(9);
    let mut d = Diffs::default();
    let n = iters();
    for i in 0..n {
        if i == n / 2 {
            for dll in ['u', 'U'] {
                o.ask(&format!("setlocale {dll} German_Germany.1252"));
            }
        }
        let wide = i % 2 == 1;
        let opt = r.below(8);
        let f = format(&mut r, wide);
        let inp = input(&mut r, wide);
        let line = if wide {
            format!("wscanf {{}} {opt:x} {} {}", hex16(&f), hex16(&inp))
        } else {
            let fb: Vec<u8> = f.iter().map(|&c| c as u8).collect();
            let ib: Vec<u8> = inp.iter().map(|&c| c as u8).collect();
            format!("scanf {{}} {opt:x} {} {}", hex(&fb), hex(&ib))
        };
        let a = o.ask(&line.replace("{}", "u"));
        let b = o.ask(&line.replace("{}", "U"));
        if a == b {
            continue;
        }
        if f.contains(&u16::from(b'j')) {
            let i64f: Vec<u16> = f
                .iter()
                .flat_map(|&c| {
                    if c == u16::from(b'j') {
                        vec![0x49, 0x36, 0x34]
                    } else {
                        vec![c]
                    }
                })
                .collect();
            let l9 = if wide {
                format!("wscanf u {opt:x} {} {}", hex16(&i64f), hex16(&inp))
            } else {
                let fb: Vec<u8> = i64f.iter().map(|&c| c as u8).collect();
                let ib: Vec<u8> = inp.iter().map(|&c| c as u8).collect();
                format!("scanf u {opt:x} {} {}", hex(&fb), hex(&ib))
            };
            if o.ask(&l9) == b {
                d.known("wine9-j");
                continue;
            }
        }
        d.add(format!("{line}: wine {a} ours {b}"));
    }
    d.finish("scanf_faces", n);
}
