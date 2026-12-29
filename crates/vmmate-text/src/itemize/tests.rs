// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/usp10/tests/usp10.c
//   Copyright 2006 Jeff Latimer
//   Copyright 2006 Hans Leidekker
//   Copyright 2010 CodeWeavers, Aric Stewart
//! Itemization, BiDi, ScriptLayout, ScriptIsComplex and ScriptBreak against Wine's own code.
//!
//! `wine_oracle.txt` holds cases and the answers of Wine's C (usp10.c `_ItemizeInternal`,
//! `ScriptIsComplex`, `ScriptLayout`, bidi.c, breaking.c and the generated tables, compiled
//! natively with a GetStringTypeW mock; harness in `oracle/`): the strings of Wine's
//! dlls/usp10/tests/usp10.c test_ScriptItemize under eight SCRIPT_CONTROL/SCRIPT_STATE setups,
//! plus seeded random strings. Each line carries the CT_CTYPE1/CT_CTYPE2 values its mock
//! returned, so both sides see the same character types. A larger oracle run can be checked with
//! `VMMATE_TEXT_ORACLE=<file> cargo test -p vmmate-text -- --ignored oracle_file`.

use super::*;
use crate::bidi;
use crate::brk;
use crate::types::SCRIPT_LOGATTR;

/// Character types given per string position; locale answers fixed.
struct MockNls<'a> {
    base: &'a [u16],
    ct1: &'a [u16],
    ct2: &'a [u16],
}

impl MockNls<'_> {
    fn offset(&self, s: &[u16]) -> usize {
        (s.as_ptr() as usize - self.base.as_ptr() as usize) / 2
    }
}

impl Nls for MockNls<'_> {
    fn ctype1(&self, s: &[u16], out: &mut [u16]) {
        let o = self.offset(s);
        out[..s.len()].copy_from_slice(&self.ct1[o..o + s.len()]);
    }
    fn ctype2(&self, s: &[u16], out: &mut [u16]) {
        let o = self.offset(s);
        out[..s.len()].copy_from_slice(&self.ct2[o..o + s.len()]);
    }
    fn convert_default_locale(&self, lcid: u32) -> u32 {
        if lcid == LOCALE_USER_DEFAULT {
            0x0409
        } else {
            lcid
        }
    }
    fn is_valid_locale(&self, lcid: u32) -> bool {
        matches!(lcid, 0x0409 | 0x0401 | 0x0429 | 0x040d | 0x041e | 0x0439)
    }
    fn digit_substitution(&self, lcid: u32) -> Option<u32> {
        match lcid {
            0x0401 => Some(0),
            0x0429 => Some(2),
            0x041e => Some(3),
            0x0439 => None,
            _ => Some(1),
        }
    }
}

fn parse_list(t: &str) -> Vec<u32> {
    if t == "-" {
        return Vec::new();
    }
    t.split(',')
        .map(|x| u32::from_str_radix(x, 16).unwrap())
        .collect()
}

fn hexl<T: std::fmt::LowerHex>(v: &[T]) -> String {
    v.iter()
        .map(|x| format!("{x:x}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// Runs one oracle case line (`I`/`C`/`L`/`B`/`D`) and formats the answer as the C harness does.
fn run_case(line: &str) -> String {
    let tok: Vec<&str> = line.split_whitespace().collect();
    match tok[0] {
        "I" => {
            let ctrl =
                (tok[1] != "-").then(|| SCRIPT_CONTROL(u32::from_str_radix(tok[1], 16).unwrap()));
            let state =
                (tok[2] != "-").then(|| SCRIPT_STATE(u16::from_str_radix(tok[2], 16).unwrap()));
            let max: i32 = tok[3].parse().unwrap();
            let with_tags = tok[4] == "1";
            let s: Vec<u16> = parse_list(tok[5]).into_iter().map(|x| x as u16).collect();
            let ct1: Vec<u16> = parse_list(tok[6]).into_iter().map(|x| x as u16).collect();
            let ct2: Vec<u16> = parse_list(tok[7]).into_iter().map(|x| x as u16).collect();
            let nls = MockNls {
                base: &s,
                ct1: &ct1,
                ct2: &ct2,
            };
            let fill = SCRIPT_ITEM {
                iCharPos: 0xabab_abab_u32 as i32,
                a: SCRIPT_ANALYSIS {
                    w: 0xabab,
                    s: SCRIPT_STATE(0xabab),
                },
            };
            let mut items = vec![fill; max as usize];
            let mut tags = vec![u32::MAX; max as usize];
            let mut ni = -7;
            let hr = itemize(
                &nls,
                &s,
                max,
                ctrl.as_ref(),
                state.as_ref(),
                &mut items,
                with_tags.then_some(&mut tags[..]),
                &mut ni,
            );
            let m = items
                .iter()
                .take_while(|it| it.iCharPos != fill.iCharPos)
                .count();
            let mut out = format!("{:08x} {ni}", hr as u32);
            for it in &items[..m] {
                out += &format!(" {:x}/{:x}/{:x}", it.iCharPos, it.a.w, it.a.s.0);
            }
            out += " |";
            if with_tags {
                for t in &tags[..m] {
                    out += &format!(" {t:x}");
                }
            }
            out
        }
        "C" => {
            let flag = u32::from_str_radix(tok[1], 16).unwrap();
            let s: Vec<u16> = parse_list(tok[2]).into_iter().map(|x| x as u16).collect();
            let ct1: Vec<u16> = parse_list(tok[3]).into_iter().map(|x| x as u16).collect();
            let ct2: Vec<u16> = parse_list(tok[4]).into_iter().map(|x| x as u16).collect();
            let nls = MockNls {
                base: &s,
                ct1: &ct1,
                ct2: &ct2,
            };
            format!("{:08x}", is_complex(&nls, &s, flag) as u32)
        }
        "L" => {
            let lv: Vec<u8> = parse_list(tok[1]).into_iter().map(|x| x as u8).collect();
            let mut v2l = vec![0i32; lv.len()];
            let mut l2v = vec![0i32; lv.len()];
            assert_eq!(layout(&lv, Some(&mut v2l), Some(&mut l2v)), S_OK);
            format!("{} {}", hexl(&v2l), hexl(&l2v))
        }
        "B" => {
            let s: Vec<u16> = parse_list(tok[1]).into_iter().map(|x| x as u16).collect();
            let mut la = vec![SCRIPT_LOGATTR(0xff); s.len()];
            assert_eq!(
                brk::script_break(&s, &SCRIPT_ANALYSIS::default(), &mut la),
                S_OK
            );
            hexl(&la.iter().map(|a| a.0).collect::<Vec<_>>())
        }
        "D" => {
            let c = SCRIPT_CONTROL(u32::from_str_radix(tok[1], 16).unwrap());
            let st = SCRIPT_STATE(u16::from_str_radix(tok[2], 16).unwrap());
            let s: Vec<u16> = parse_list(tok[3]).into_iter().map(|x| x as u16).collect();
            let mut lv = vec![0u16; s.len()];
            let mut ov = vec![0u16; s.len()];
            let mut sg = vec![0u16; s.len()];
            bidi::determine_levels(&s, &st, &c, &mut lv, &mut ov);
            bidi::get_strengths(&s, &c, &mut sg);
            format!("{} {} {}", hexl(&lv), hexl(&ov), hexl(&sg))
        }
        k => panic!("unknown case kind {k}"),
    }
}

/// Checks `case => answer` lines; returns (cases, mismatches).
fn check_lines(text: &str) -> (usize, Vec<String>) {
    let mut n = 0;
    let mut bad = Vec::new();
    for line in text
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let (case, want) = line.split_once(" => ").expect("case => answer");
        let got = run_case(case);
        n += 1;
        if got.trim_end() != want.trim_end() {
            bad.push(format!("{case}\n  wine: {want}\n  rust: {got}"));
        }
    }
    (n, bad)
}

#[test]
fn wine_oracle() {
    let (n, bad) = check_lines(include_str!("wine_oracle.txt"));
    assert!(n > 1000, "{n} cases");
    assert!(
        bad.is_empty(),
        "{} of {n} differ from Wine:\n{}",
        bad.len(),
        bad[..bad.len().min(10)].join("\n")
    );
}

#[test]
#[ignore = "needs VMMATE_TEXT_ORACLE=<case => answer file>"]
fn oracle_file() {
    let path = std::env::var("VMMATE_TEXT_ORACLE").expect("VMMATE_TEXT_ORACLE");
    let text = std::fs::read_to_string(path).unwrap();
    let (n, bad) = check_lines(&text);
    assert!(
        bad.is_empty(),
        "{} of {n} differ from Wine:\n{}",
        bad.len(),
        bad[..bad.len().min(10)].join("\n")
    );
}

/// A rule-based stand-in for GetStringTypeW: enough for the hand-written vectors below.
pub(crate) struct SimpleNls;

fn simple_ctype1(c: u16) -> u16 {
    const DEFINED: u16 = 0x200;
    match c {
        0x30..=0x39 => DEFINED | C1_DIGIT | 0x80,
        0x41..=0x5a => DEFINED | 0x100 | 0x1,
        0x61..=0x7a => DEFINED | 0x100 | 0x2,
        0x20 => DEFINED | 0x8 | 0x40,
        0x00..=0x1f | 0x7f | 0x200b..=0x200f | 0x202a..=0x202e | 0x2066..=0x2069 => {
            DEFINED | C1_CNTRL
        }
        0x21..=0x7e => DEFINED | C1_PUNCT,
        _ => DEFINED | 0x100,
    }
}

fn simple_ctype2(c: u16) -> u16 {
    match bidi::direction(c) {
        bidi::L => 1,
        bidi::R | bidi::AL => 2,
        bidi::EN => 3,
        bidi::ES => 4,
        bidi::ET => 5,
        bidi::AN => 6,
        bidi::CS => 7,
        bidi::B => 8,
        bidi::S => 9,
        bidi::WS => 10,
        bidi::ON => 11,
        _ => 0,
    }
}

impl Nls for SimpleNls {
    fn ctype1(&self, s: &[u16], out: &mut [u16]) {
        for (o, &c) in out.iter_mut().zip(s) {
            *o = simple_ctype1(c);
        }
    }
    fn ctype2(&self, s: &[u16], out: &mut [u16]) {
        for (o, &c) in out.iter_mut().zip(s) {
            *o = simple_ctype2(c);
        }
    }
    fn convert_default_locale(&self, lcid: u32) -> u32 {
        if lcid == LOCALE_USER_DEFAULT {
            0x0409
        } else {
            lcid
        }
    }
    fn is_valid_locale(&self, lcid: u32) -> bool {
        matches!(lcid, 0x0409 | 0x0401 | 0x0429 | 0x041e | 0x0439)
    }
    fn digit_substitution(&self, lcid: u32) -> Option<u32> {
        match lcid {
            0x0401 => Some(0),
            0x0429 => Some(2),
            0x041e => Some(3),
            0x0439 => None,
            _ => Some(1),
        }
    }
}

fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn run(
    s: &[u16],
    c: Option<&SCRIPT_CONTROL>,
    st: Option<&SCRIPT_STATE>,
    max: i32,
) -> (HRESULT, Vec<SCRIPT_ITEM>) {
    let mut items = vec![SCRIPT_ITEM::default(); max as usize];
    let mut n = 0;
    let hr = itemize(&SimpleNls, s, max, c, st, &mut items, None, &mut n);
    items.truncate(if hr == S_OK { n as usize + 1 } else { 0 });
    (hr, items)
}

#[test]
fn itemize_args() {
    let c = SCRIPT_CONTROL::default();
    let st = SCRIPT_STATE::default();
    let t = w("test");
    let mut items = [SCRIPT_ITEM::default(); 10];
    let mut n = 0;
    assert_eq!(
        itemize(
            &SimpleNls,
            &t,
            1,
            Some(&c),
            Some(&st),
            &mut items,
            None,
            &mut n
        ),
        E_INVALIDARG
    );
    assert_eq!(
        itemize(&SimpleNls, &[], 10, None, None, &mut items, None, &mut n),
        E_INVALIDARG
    );
    // two items need three entries
    assert_eq!(
        itemize(
            &SimpleNls,
            &w("ab12"),
            2,
            None,
            None,
            &mut items,
            None,
            &mut n
        ),
        E_OUTOFMEMORY
    );
    assert_eq!(
        itemize(
            &SimpleNls,
            &w("ab12"),
            3,
            None,
            None,
            &mut items,
            None,
            &mut n
        ),
        S_OK
    );
    assert_eq!(n, 2);
    // a buffer shorter than max_items fails like running out of max_items
    assert_eq!(
        itemize(
            &SimpleNls,
            &w("ab12"),
            10,
            None,
            None,
            &mut items[..2],
            None,
            &mut n
        ),
        E_OUTOFMEMORY
    );
    assert_eq!(
        itemize(&SimpleNls, &w("ab"), 10, None, None, &mut [], None, &mut n),
        E_INVALIDARG
    );
}

#[test]
fn itemize_usp10_vectors() {
    let c = SCRIPT_CONTROL::default();
    let mut st = SCRIPT_STATE::default();
    // test1 "test": one Latin item; at paragraph level 1 the item is at level 2
    let (hr, it) = run(&w("test"), None, None, 15);
    assert_eq!((hr, it.len()), (S_OK, 2));
    assert_eq!(
        (it[0].iCharPos, it[0].a.eScript(), it[1].iCharPos),
        (0, crate::script::SCRIPT_LATIN, 4)
    );
    st.set_uBidiLevel(1);
    let (_, it) = run(&w("test"), Some(&c), Some(&st), 15);
    assert_eq!(
        (it[0].a.fRTL(), it[0].a.fLayoutRTL(), it[0].a.s.uBidiLevel()),
        (0, 0, 2)
    );
    // test49: Hebrew, space, "12.12": t491 = {0: RTL level 1}, {2: number, layout RTL, level 2}
    st.set_uBidiLevel(0);
    let (_, it) = run(
        &[0x05e9, 0x20, 0x31, 0x32, 0x2e, 0x31, 0x32],
        Some(&c),
        Some(&st),
        15,
    );
    assert_eq!(it.len(), 3);
    assert_eq!((it[0].a.fRTL(), it[0].a.s.uBidiLevel()), (1, 1));
    assert_eq!(
        (
            it[1].iCharPos,
            it[1].a.fRTL(),
            it[1].a.fLayoutRTL(),
            it[1].a.s.uBidiLevel()
        ),
        (2, 0, 1, 2)
    );
    assert_eq!(it[2].iCharPos, 7);
}

#[test]
fn itemize_newlines() {
    // test_newlines: CR/LF are their own items
    for (s, want) in [
        ("text\rtext", 3),
        ("text\ntext", 3),
        ("text\r\ntext", 4),
        ("text\n\rtext", 4),
        ("1234\n\r1234", 4),
    ] {
        let (hr, it) = run(&w(s), None, None, 5);
        assert_eq!((hr, it.len() - 1), (S_OK, want), "{s:?}");
    }
}

#[test]
fn is_complex_vectors() {
    let t2 = w("1");
    let t = [0x202a, 0x31, 0x202c];
    assert_eq!(is_complex(&SimpleNls, &t2, SIC_ASCIIDIGIT), S_OK);
    assert_eq!(is_complex(&SimpleNls, &t2, SIC_COMPLEX), S_FALSE);
    assert_eq!(
        is_complex(&SimpleNls, &t2, SIC_COMPLEX | SIC_ASCIIDIGIT),
        S_OK
    );
    assert_eq!(is_complex(&SimpleNls, &t, SIC_NEUTRAL | SIC_COMPLEX), S_OK);
    // todo_wine in usp10.c (Windows: S_FALSE): Wine finds the neutral numeric '1'
    assert_eq!(is_complex(&SimpleNls, &t, SIC_NEUTRAL), S_OK);
    assert_eq!(is_complex(&SimpleNls, &t, SIC_COMPLEX), S_OK);
    assert_eq!(is_complex(&SimpleNls, &t, 0), S_FALSE);
    assert_eq!(is_complex(&SimpleNls, &t2, !0), S_OK);
    assert_eq!(is_complex(&SimpleNls, &[], SIC_ASCIIDIGIT), S_FALSE);
}

#[test]
fn layout_vectors() {
    let levels: [[u8; 10]; 15] = [
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        [2, 2, 2, 2, 2, 2, 2, 2, 2, 2],
        [3, 3, 3, 3, 3, 3, 3, 3, 3, 3],
        [0, 0, 0, 0, 0, 1, 1, 1, 1, 1],
        [1, 1, 1, 2, 2, 2, 1, 1, 1, 1],
        [2, 2, 2, 1, 1, 1, 2, 2, 2, 2],
        [0, 0, 1, 1, 2, 2, 1, 1, 0, 0],
        [1, 1, 2, 2, 3, 3, 2, 2, 1, 1],
        [0, 0, 1, 1, 2, 2, 1, 1, 0, 1],
        [1, 0, 1, 2, 2, 1, 2, 1, 0, 1],
        [1, 2, 0, 0, 0, 0, 0, 0, 0, 0],
        [2, 2, 2, 0, 0, 0, 0, 0, 0, 0],
        [2, 2, 2, 4, 4, 4, 1, 1, 0, 0],
        [1, 2, 3, 0, 3, 2, 1, 0, 0, 0],
    ];
    let l2v: [[i32; 10]; 15] = [
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
        [9, 8, 7, 6, 5, 4, 3, 2, 1, 0],
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
        [9, 8, 7, 6, 5, 4, 3, 2, 1, 0],
        [0, 1, 2, 3, 4, 9, 8, 7, 6, 5],
        [9, 8, 7, 4, 5, 6, 3, 2, 1, 0],
        [7, 8, 9, 6, 5, 4, 0, 1, 2, 3],
        [0, 1, 7, 6, 4, 5, 3, 2, 8, 9],
        [9, 8, 2, 3, 5, 4, 6, 7, 1, 0],
        [0, 1, 7, 6, 4, 5, 3, 2, 8, 9],
        [0, 1, 7, 5, 6, 4, 3, 2, 8, 9],
        [1, 0, 2, 3, 4, 5, 6, 7, 8, 9],
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
        [2, 3, 4, 5, 6, 7, 1, 0, 8, 9],
        [2, 0, 1, 3, 5, 6, 4, 7, 8, 9],
    ];
    let v2l: [[i32; 10]; 15] = [
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
        [9, 8, 7, 6, 5, 4, 3, 2, 1, 0],
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
        [9, 8, 7, 6, 5, 4, 3, 2, 1, 0],
        [0, 1, 2, 3, 4, 9, 8, 7, 6, 5],
        [9, 8, 7, 6, 3, 4, 5, 2, 1, 0],
        [6, 7, 8, 9, 5, 4, 3, 0, 1, 2],
        [0, 1, 7, 6, 4, 5, 3, 2, 8, 9],
        [9, 8, 2, 3, 5, 4, 6, 7, 1, 0],
        [0, 1, 7, 6, 4, 5, 3, 2, 8, 9],
        [0, 1, 7, 6, 5, 3, 4, 2, 8, 9],
        [1, 0, 2, 3, 4, 5, 6, 7, 8, 9],
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
        [7, 6, 0, 1, 2, 3, 4, 5, 8, 9],
        [1, 2, 0, 3, 6, 4, 5, 7, 8, 9],
    ];
    for i in 0..levels.len() {
        let (mut a, mut b) = ([0i32; 10], [0i32; 10]);
        assert_eq!(layout(&levels[i], Some(&mut a), Some(&mut b)), S_OK);
        assert_eq!((a, b), (v2l[i], l2v[i]), "levels {i}");
    }
    assert_eq!(layout(&levels[0], None, None), E_INVALIDARG);
}

#[test]
fn digit_substitution() {
    let mut sds = SCRIPT_DIGITSUBSTITUTE::default();
    assert_eq!(
        record_digit_substitution(&SimpleNls, LOCALE_USER_DEFAULT, &mut sds),
        S_OK
    );
    assert_eq!(
        (sds.langs, sds.DigitSubstitute),
        (0x0009_0009, SCRIPT_DIGITSUBSTITUTE_NONE)
    );
    assert_eq!(
        record_digit_substitution(&SimpleNls, 0x0401, &mut sds),
        S_OK
    );
    assert_eq!(
        (sds.langs, sds.DigitSubstitute),
        (0x0001_0001, SCRIPT_DIGITSUBSTITUTE_CONTEXT)
    );
    assert_eq!(
        record_digit_substitution(&SimpleNls, 0x0429, &mut sds),
        S_OK
    );
    assert_eq!(
        (sds.langs, sds.DigitSubstitute),
        (0x0029_0029, SCRIPT_DIGITSUBSTITUTE_NATIONAL)
    );
    sds.DigitSubstitute = 0x1200;
    assert_eq!(
        record_digit_substitution(&SimpleNls, 0x041e, &mut sds),
        S_OK
    );
    assert_eq!(
        (sds.langs, sds.DigitSubstitute),
        (0x001e_0009, 0x1200 | SCRIPT_DIGITSUBSTITUTE_TRADITIONAL)
    );
    // the languages are written before the locale query fails
    assert_eq!(
        record_digit_substitution(&SimpleNls, 0x0439, &mut sds),
        E_INVALIDARG
    );
    assert_eq!(sds.langs, 0x0039_0009);
    assert_eq!(
        record_digit_substitution(&SimpleNls, 0x0412, &mut sds),
        E_INVALIDARG
    );

    let mut sc = SCRIPT_CONTROL(0x0001_0000);
    let mut ss = SCRIPT_STATE(0x0100);
    assert_eq!(
        apply_digit_substitution(&SimpleNls, None, &mut sc, &mut ss),
        S_OK
    );
    assert_eq!((sc.0, ss.0), (9, 0));
    let bad = SCRIPT_DIGITSUBSTITUTE {
        langs: 0,
        DigitSubstitute: 4,
        dwReserved: 0,
    };
    assert_eq!(
        apply_digit_substitution(&SimpleNls, Some(&bad), &mut sc, &mut ss),
        E_INVALIDARG
    );
    let high = SCRIPT_DIGITSUBSTITUTE {
        langs: 0,
        DigitSubstitute: 0x101,
        dwReserved: 0,
    };
    assert_eq!(
        apply_digit_substitution(&SimpleNls, Some(&high), &mut sc, &mut ss),
        S_OK
    );
}

#[test]
fn script_break_vectors() {
    let t = [0x20u16, 0x0d, 0x0a];
    let sa = SCRIPT_ANALYSIS::default();
    let mut la = [SCRIPT_LOGATTR(0); 3];
    assert_eq!(
        brk::script_break(&t[..0], &sa, &mut la),
        crate::types::E_FAIL
    );
    assert_eq!(brk::script_break(&t, &sa, &mut la[..2]), E_INVALIDARG);
    for (k, ws) in [(0, 1), (1, 0), (2, 0)] {
        let mut one = [SCRIPT_LOGATTR(0)];
        assert_eq!(brk::script_break(&t[k..=k], &sa, &mut one), S_OK);
        let a = one[0];
        assert_eq!(
            (
                a.fSoftBreak(),
                a.fWhiteSpace(),
                a.fCharStop(),
                a.fWordStop(),
                a.fInvalid()
            ),
            (0, ws, 1, 0, 0)
        );
    }
    // "ab cd": a break opportunity before "c" only
    let s = w("ab cd");
    let mut la = [SCRIPT_LOGATTR(0); 5];
    assert_eq!(brk::script_break(&s, &sa, &mut la), S_OK);
    assert_eq!(la.map(|a| a.fSoftBreak()), [0, 0, 0, 1, 0]);
}

/// The itemizer's fast path assumes a string without R/AL/AN/explicit classes, at an even
/// paragraph level, has every level equal to that level (so Wine drops the levels). Checked
/// here for every BMP unit alone and for mixed strings, with and without an override.
#[test]
fn fast_path_levels_are_uniform() {
    for c in 0..0x0590u16 {
        assert!(!bidi::is_rtl_or_explicit(c), "{c:#x}");
    }
    let ltr: Vec<u16> = (0..=0xffffu16)
        .filter(|&c| !bidi::is_rtl_or_explicit(c))
        .collect();
    let ctl = SCRIPT_CONTROL::default();
    let check = |s: &[u16], st: &SCRIPT_STATE| {
        let mut lv = vec![0u16; s.len()];
        let mut ov = vec![0u16; s.len()];
        bidi::determine_levels(s, st, &ctl, &mut lv, &mut ov);
        assert!(lv.iter().all(|&l| l == st.uBidiLevel()), "{s:x?} {lv:?}");
    };
    for level in [0u16, 2] {
        for ovr in [0, 1] {
            let mut st = SCRIPT_STATE::default();
            st.set_uBidiLevel(level);
            st.set_fOverrideDirection(ovr);
            let step = if ovr == 0 && level == 0 { 1 } else { 7 };
            for &c in ltr.iter().step_by(step) {
                check(&[c], &st);
            }
            let mut x: u32 = 12345;
            let mut next = || {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                (x >> 8) as usize
            };
            for _ in 0..2000 {
                let n = 1 + next() % 24;
                let s: Vec<u16> = (0..n).map(|_| ltr[next() % ltr.len()]).collect();
                check(&s, &st);
            }
        }
    }
}

// ------------------------------------------------------------------ incremental

fn full_items(s: &[u16], st: &SCRIPT_STATE) -> (Vec<SCRIPT_ITEM>, bool) {
    let ctl = SCRIPT_CONTROL::default();
    let num = s.len() + 1;
    let mut items = vec![SCRIPT_ITEM::default(); num];
    let mut cnt = 0;
    let mut plain = false;
    let hr = itemize_ex(
        &SimpleNls,
        s,
        num as i32,
        Some(&ctl),
        Some(st),
        &mut items,
        None,
        &mut cnt,
        &mut plain,
    );
    assert_eq!(hr, S_OK);
    items.truncate(cnt as usize + 1);
    (items, plain)
}

fn shared(a: &[u16], b: &[u16]) -> (usize, usize) {
    let p = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let max = a.len().min(b.len()) - p;
    let s = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take(max)
        .take_while(|(x, y)| x == y)
        .count();
    (p, s)
}

struct Lcg(u64);
impl Lcg {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) as usize) % n.max(1)
    }
}

/// Random edits: whenever the incremental itemize answers, its items are the full itemize's;
/// a text with RTL, Arabic numbers, joiners, dandas or diacritics never takes it.
fn edit_differential(alphabet: &[u16], seed: u64, rounds: usize, level: u16) -> (usize, usize) {
    let mut rng = Lcg(seed);
    let mut st = SCRIPT_STATE::default();
    st.set_uBidiLevel(level);
    let mut text: Vec<u16> = (0..20 + rng.below(80))
        .map(|_| alphabet[rng.below(alphabet.len())])
        .collect();
    let (mut items, mut plain) = full_items(&text, &st);
    let (mut hits, mut plain_edits) = (0, 0);
    for round in 0..rounds {
        let old = text.clone();
        let n = text.len();
        match rng.below(6) {
            0..=2 => text.push(alphabet[rng.below(alphabet.len())]),
            3 => {
                let at = rng.below(n + 1);
                for _ in 0..1 + rng.below(4) {
                    text.insert(at, alphabet[rng.below(alphabet.len())]);
                }
            }
            4 if n > 8 => {
                let at = rng.below(n - 3);
                text.drain(at..at + 1 + rng.below(3));
            }
            _ if n > 0 => {
                let at = rng.below(n);
                text[at] = alphabet[rng.below(alphabet.len())];
            }
            _ => text.push(0x61),
        }
        let (new_items, new_plain) = full_items(&text, &st);
        if plain {
            plain_edits += 1;
            let (p, s) = shared(&old, &text);
            if let Some(inc) = itemize_edit(&SimpleNls, old.len(), &items, &text, p, s, &st) {
                hits += 1;
                assert!(
                    new_plain,
                    "round {round}: answered for a text that is not plain"
                );
                assert_eq!(
                    inc,
                    new_items,
                    "round {round} level {level} old {:?} new {:?}",
                    String::from_utf16_lossy(&old),
                    String::from_utf16_lossy(&text)
                );
            }
        }
        // keep lines long enough to edit, short enough to stay fast
        if text.len() > 400 {
            text.drain(..200);
            let r = full_items(&text, &st);
            items = r.0;
            plain = r.1;
            continue;
        }
        items = new_items;
        plain = new_plain;
    }
    (hits, plain_edits)
}

#[test]
fn itemize_edit_equals_full_latin() {
    let alphabet: Vec<u16> = "ab cd  EF 12 3.,;'#\t\u{1}xyz".encode_utf16().collect();
    let mut hits = 0;
    for seed in 1..=8 {
        for level in [0, 2] {
            hits += edit_differential(&alphabet, seed * 7919, 400, level).0;
        }
    }
    assert!(hits > 4000, "{hits} incremental itemizations");
}

#[test]
fn itemize_edit_equals_full_mixed_scripts() {
    // surrogate pairs and lone halves, CJK, Cyrillic, Greek, Devanagari (no danda), Thai digits
    let alphabet: Vec<u16> = "a b\u{1F600}\u{4E00}\u{0416}\u{03B1}\u{0915}\u{0E51} 9"
        .encode_utf16()
        .chain([0xD83D, 0xDE00, 0xDC00, 0x20, 0x20])
        .collect();
    let mut hits = 0;
    for seed in 1..=8 {
        hits += edit_differential(&alphabet, seed * 104_729, 400, 0).0;
    }
    assert!(hits > 1000, "{hits} incremental itemizations");
}

#[test]
fn itemize_edit_declines_bidi_and_nonlocal() {
    // Hebrew, Arabic, Arabic-Indic digits, ZWJ, danda, combining acute: each makes a text that
    // is not plain, so an edit that brings one in must itemize in full (asserted inside)
    let alphabet: Vec<u16> = "ab cd ef gh \u{05D0}\u{0627}\u{0661}\u{200D}\u{0964}\u{0301}\u{202B}"
        .encode_utf16()
        .collect();
    for seed in 1..=8 {
        let _ = edit_differential(&alphabet, seed * 31, 300, 0);
    }
    // and an odd paragraph level never takes it
    let st = {
        let mut st = SCRIPT_STATE::default();
        st.set_uBidiLevel(1);
        st
    };
    let old: Vec<u16> = "hello world".encode_utf16().collect();
    let new: Vec<u16> = "hello worlds".encode_utf16().collect();
    let (items, _) = full_items(&old, &SCRIPT_STATE::default());
    assert!(itemize_edit(&SimpleNls, old.len(), &items, &new, 11, 0, &st).is_none());
    // inserting Arabic into a plain line declines
    let new: Vec<u16> = "hello \u{0627}world".encode_utf16().collect();
    let (p, s) = shared(&old, &new);
    assert!(
        itemize_edit(
            &SimpleNls,
            old.len(),
            &items,
            &new,
            p,
            s,
            &SCRIPT_STATE::default()
        )
        .is_none()
    );
}

/// Wine's new_script stays -1 until the loop (positions >= 1) meets a non-space: a control
/// character at position 0 followed by spaces makes no runs of its own.
#[test]
fn itemize_edit_control_at_start() {
    let st = SCRIPT_STATE::default();
    for (old, new) in [
        ("\t   abc", "\t   abcd"),
        ("\t   abc", "\t    abc"),
        ("\t a", "\t ab"),
        ("x\t  y", "x\t   y"),
        ("  ab  cd", "  ab  cde"),
        ("  ab  cd", "  ab x cd"),
    ] {
        let (o, n): (Vec<u16>, Vec<u16>) =
            (old.encode_utf16().collect(), new.encode_utf16().collect());
        let (items, plain) = full_items(&o, &st);
        assert!(plain);
        let (p, s) = shared(&o, &n);
        let want = full_items(&n, &st).0;
        if let Some(got) = itemize_edit(&SimpleNls, o.len(), &items, &n, p, s, &st) {
            assert_eq!(got, want, "{old:?} -> {new:?}");
        }
    }
}

/// SimpleNls with its Latin-1 scripts kept (the faces' [`Nls::latin1`]).
struct MemoNls(Latin1);

impl Nls for MemoNls {
    fn ctype1(&self, s: &[u16], out: &mut [u16]) {
        SimpleNls.ctype1(s, out);
    }
    fn ctype2(&self, s: &[u16], out: &mut [u16]) {
        SimpleNls.ctype2(s, out);
    }
    fn convert_default_locale(&self, lcid: u32) -> u32 {
        SimpleNls.convert_default_locale(lcid)
    }
    fn is_valid_locale(&self, lcid: u32) -> bool {
        SimpleNls.is_valid_locale(lcid)
    }
    fn digit_substitution(&self, lcid: u32) -> Option<u32> {
        SimpleNls.digit_substitution(lcid)
    }
    fn latin1(&self) -> Option<&Latin1> {
        Some(&self.0)
    }
}

#[test]
fn latin1_memo_changes_nothing() {
    // The kept Latin-1 scripts give every itemization exactly what the per-call
    // character types give, with and without control/state, over Latin-1 mixed with other scripts
    let memo = MemoNls(Latin1::new(&SimpleNls).expect("SimpleNls answers"));
    let pool: Vec<u16> = (0u16..0x100)
        .chain([
            0x5d0, 0x627, 0x661, 0x915, 0x964, 0x200d, 0x202b, 0x202c, 0x3042, 0x4e00, 0xd83d,
            0xde00, 0x2212,
        ])
        .collect();
    let mut x = 0x9e37_79b9u32;
    let mut rnd = || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x
    };
    for case in 0..3000 {
        let n = 1 + (rnd() % 40) as usize;
        let s: Vec<u16> = (0..n)
            .map(|_| pool[(rnd() as usize) % pool.len()])
            .collect();
        let c = SCRIPT_CONTROL::default();
        let mut st = SCRIPT_STATE::default();
        st.set_uBidiLevel((case % 2) as u16);
        for (cc, ss) in [(None, None), (Some(&c), Some(&st))] {
            let mut a = vec![SCRIPT_ITEM::default(); 64];
            let mut b = vec![SCRIPT_ITEM::default(); 64];
            let (mut na, mut nb) = (0, 0);
            let ha = itemize(&SimpleNls, &s, 64, cc, ss, &mut a, None, &mut na);
            let hb = itemize(&memo, &s, 64, cc, ss, &mut b, None, &mut nb);
            assert_eq!((ha, na), (hb, nb), "{s:x?}");
            assert_eq!(format!("{a:?}"), format!("{b:?}"), "{s:x?}");
        }
    }
}

/// An NLS layer whose GetStringTypeW fails (leaves the output alone).
struct FailingNls;

impl Nls for FailingNls {
    fn ctype1(&self, _: &[u16], _: &mut [u16]) {}
    fn ctype2(&self, s: &[u16], out: &mut [u16]) {
        SimpleNls.ctype2(s, out);
    }
    fn convert_default_locale(&self, lcid: u32) -> u32 {
        lcid
    }
    fn is_valid_locale(&self, _: u32) -> bool {
        true
    }
    fn digit_substitution(&self, _: u32) -> Option<u32> {
        None
    }
}

#[test]
fn latin1_memo_is_not_made_from_a_failed_query() {
    // No scripts cached from character types never written
    assert!(Latin1::new(&FailingNls).is_none());
}
