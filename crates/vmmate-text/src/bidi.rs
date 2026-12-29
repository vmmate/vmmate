// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/gdi32/uniscribe/bidi.c
//   Copyright 2003 Shachar Shemesh
//   Copyright 2007 Maarten Lankhorst
//   Copyright 2010 CodeWeavers, Aric Stewart
//   Copyright (C) 1999-2005, ASMUS, Inc.
// - dlls/gdi32/uniscribe/usp10.c
//   Copyright 2005 Steven Edwards for CodeWeavers
//   Copyright 2006 Hans Leidekker
//   Copyright 2010 CodeWeavers, Aric Stewart
// - dlls/gdi32/uniscribe/usp10_internal.h
//   Copyright 2010 CodeWeavers, Aric Stewart
//
// bidi.c also carries this notice (the Rust version here is modified):
//
// Code derived from the modified reference implementation
// that was found in revision 17 of http://unicode.org/reports/tr9/
// "Unicode Standard Annex #9: THE BIDIRECTIONAL ALGORITHM"
//
// -- Copyright (C) 1999-2005, ASMUS, Inc.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of the Unicode data files and any associated documentation (the
// "Data Files") or Unicode software and any associated documentation (the
// "Software") to deal in the Data Files or Software without restriction,
// including without limitation the rights to use, copy, modify, merge,
// publish, distribute, and/or sell copies of the Data Files or Software,
// and to permit persons to whom the Data Files or Software are furnished
// to do so, provided that (a) the above copyright notice(s) and this
// permission notice appear with all copies of the Data Files or Software,
// (b) both the above copyright notice(s) and this permission notice appear
// in associated documentation, and (c) there is clear notice in each
// modified Data File or in the Software as well as in the documentation
// associated with the Data File(s) or Software that the data or software
// has been modified.
//! UAX #9 as Wine's `dlls/gdi32/uniscribe/bidi.c` applies it: `BIDI_DetermineLevels`,
//! `BIDI_GetStrengths`, `BIDI_ReorderV2lLevel`/`BIDI_ReorderL2vLevel`, plus the character tables
//! (bidi class, bracket pairs, mirroring).
//!
//! Wine's code is followed step for step, quirks included (it derives from the rev. 17 reference
//! implementation with later isolate/bracket additions and does not match a current UAX #9 in
//! every corner): apps see these levels today. Where Wine reads outside its arrays (only on
//! malformed explicit-format sequences), the read is taken as "no match" and noted inline.

use crate::tables::bidi_data::{
    BIDI_BRACKET_DATA, BIDI_BRACKET_INDEX, BIDI_DIRECTION_DATA, BIDI_DIRECTION_INDEX, MIRROR_DATA,
    MIRROR_INDEX,
};
use crate::types::{SCRIPT_CONTROL, SCRIPT_STATE};

// bidi.c's `enum directions` (the values of the direction table).
/// Other neutral (also `NI`, the resolved neutral).
pub const ON: u8 = 0;
pub const L: u8 = 1;
pub const R: u8 = 2;
pub const AN: u8 = 3;
pub const EN: u8 = 4;
pub const AL: u8 = 5;
pub const NSM: u8 = 6;
pub const CS: u8 = 7;
pub const ES: u8 = 8;
pub const ET: u8 = 9;
pub const BN: u8 = 10;
pub const S: u8 = 11;
pub const WS: u8 = 12;
pub const B: u8 = 13;
pub const RLO: u8 = 14;
pub const RLE: u8 = 15;
pub const LRO: u8 = 16;
pub const LRE: u8 = 17;
pub const PDF: u8 = 18;
pub const LRI: u8 = 19;
pub const RLI: u8 = 20;
pub const FSI: u8 = 21;
pub const PDI: u8 = 22;
pub const NI: u8 = ON;

/// `BIDI_STRONG` etc. (usp10_internal.h): the values [`get_strengths`] writes.
pub const BIDI_NEUTRAL: u16 = 0;
pub const BIDI_STRONG: u16 = 1;
pub const BIDI_WEAK: u16 = 2;

const MAX_DEPTH: i32 = 125;

#[inline]
fn odd<T: Into<i32>>(x: T) -> bool {
    x.into() & 1 != 0
}

/// The bidi class of a UTF-16 code unit (`get_table_entry_32(bidi_direction_table, ch)`).
#[inline]
#[must_use]
pub fn direction(ch: u16) -> u8 {
    let c = usize::from(ch);
    BIDI_DIRECTION_DATA[(usize::from(BIDI_DIRECTION_INDEX[c >> 6]) << 6) | (c & 63)]
}

/// `get_table_entry_16(bidi_bracket_table, ch)`: 0, or low byte = signed offset to the paired
/// bracket and high byte 0 (opening) / 1 (closing).
#[inline]
#[must_use]
pub fn bracket(ch: u16) -> u16 {
    let c = usize::from(ch);
    BIDI_BRACKET_DATA[(usize::from(BIDI_BRACKET_INDEX[c >> 6]) << 6) | (c & 63)]
}

/// usp10.c's `mirror_char`: the Bidi_Mirroring_Glyph of `ch` (`wine_mirror_map`), or `ch`.
#[inline]
#[must_use]
pub fn mirror_char(ch: u16) -> u16 {
    let c = usize::from(ch);
    let m = MIRROR_DATA[(usize::from(MIRROR_INDEX[c >> 6]) << 6) | (c & 63)];
    if m != 0 { m } else { ch }
}

/// bidi.c's `classify`: the bidi class of each unit; with `fLegacyBidiClass`, `+` and `-` are
/// neutral instead of ES.
pub fn classify(s: &[u16], out: &mut [u8], c: &SCRIPT_CONTROL) {
    let legacy = c.fLegacyBidiClass() != 0;
    for (o, &ch) in out.iter_mut().zip(s) {
        let mut t = direction(ch);
        if legacy && t == ES && (ch == u16::from(b'+') || ch == u16::from(b'-')) {
            t = NI;
        }
        *o = t;
    }
}

#[inline]
fn greater_even(i: i32) -> i32 {
    if odd(i) { i + 1 } else { i + 2 }
}

#[inline]
fn greater_odd(i: i32) -> i32 {
    if odd(i) { i + 2 } else { i + 1 }
}

#[inline]
fn embedding_direction(level: i32) -> u8 {
    if odd(level) { R } else { L }
}

#[derive(Clone, Copy, Default)]
struct StackItem {
    level: i32,
    override_: u8,
    isolate: bool,
}

/// `resolveExplicit` (X1-X9). Levels of B and BN are left as they are (zero from the caller).
fn resolve_explicit(
    level: i32,
    pclass: &mut [u8],
    out_level: &mut [u16],
    out_ovr: &mut [u16],
    initial_override: bool,
) {
    let count = pclass.len();
    let mut overflow_isolate_count = 0;
    let mut overflow_embedding_count = 0;
    let mut valid_isolate_count = 0;
    let mut stack = [StackItem::default(); (MAX_DEPTH + 2) as usize];
    let mut top = (MAX_DEPTH + 1) as usize;
    stack[top] = StackItem {
        level,
        override_: NI,
        isolate: false,
    };
    macro_rules! push {
        ($l:expr, $o:expr, $i:expr) => {{
            top -= 1;
            stack[top] = StackItem {
                level: $l,
                override_: $o,
                isolate: $i,
            };
        }};
    }
    macro_rules! valid_level {
        ($x:expr) => {
            $x <= MAX_DEPTH && overflow_isolate_count == 0 && overflow_embedding_count == 0
        };
    }
    if initial_override {
        if odd(level) {
            push!(level, R, false);
        } else {
            push!(level, L, false);
        }
    }

    for i in 0..count {
        out_ovr[i] = u16::from(stack[top].override_);
        let cur = stack[top].level;
        match pclass[i] {
            // X2-X5
            c @ (RLE | LRE | RLO | LRO) => {
                let new = if c == RLE || c == RLO {
                    greater_odd(cur)
                } else {
                    greater_even(cur)
                };
                out_level[i] = cur as u16;
                if valid_level!(new) {
                    let o = match c {
                        RLO => R,
                        LRO => L,
                        _ => NI,
                    };
                    push!(new, o, false);
                } else if overflow_isolate_count == 0 {
                    overflow_embedding_count += 1;
                }
            }
            // X5a, X5b
            c @ (RLI | LRI) => {
                let new = if c == RLI {
                    greater_odd(cur)
                } else {
                    greater_even(cur)
                };
                out_level[i] = cur as u16;
                if valid_level!(new) {
                    valid_isolate_count += 1;
                    push!(new, NI, true);
                } else {
                    overflow_isolate_count += 1;
                }
            }
            // X5c
            FSI => {
                let mut new_level = 0;
                let mut skipping = 0;
                out_level[i] = cur as u16;
                for &cj in &pclass[i + 1..] {
                    if cj == LRI || cj == RLI || cj == FSI {
                        skipping += 1;
                        continue;
                    } else if cj == PDI {
                        if skipping != 0 {
                            skipping -= 1;
                        } else {
                            break;
                        }
                        continue;
                    }
                    if skipping != 0 {
                        continue;
                    }
                    if cj == L {
                        new_level = 0;
                        break;
                    } else if cj == R || cj == AL {
                        new_level = 1;
                        break;
                    }
                }
                let new = if odd(new_level) {
                    greater_odd(cur)
                } else {
                    greater_even(cur)
                };
                if valid_level!(new) {
                    valid_isolate_count += 1;
                    push!(new, NI, true);
                } else {
                    overflow_isolate_count += 1;
                }
            }
            // X6a
            PDI => {
                if overflow_isolate_count != 0 {
                    overflow_isolate_count -= 1;
                } else if valid_isolate_count == 0 {
                    // nothing
                } else {
                    overflow_embedding_count = 0;
                    while !stack[top].isolate {
                        top += 1;
                    }
                    top += 1;
                    valid_isolate_count -= 1;
                }
                out_level[i] = stack[top].level as u16;
            }
            // X7
            PDF => {
                out_level[i] = cur as u16;
                if overflow_isolate_count != 0 {
                    // nothing
                } else if overflow_embedding_count != 0 {
                    overflow_embedding_count -= 1;
                } else if !stack[top].isolate && top < (MAX_DEPTH + 1) as usize {
                    top += 1;
                }
            }
            B | BN => {}
            // X6
            _ => {
                out_level[i] = cur as u16;
                if stack[top].override_ != NI {
                    pclass[i] = stack[top].override_;
                }
            }
        }
    }
    // X9: 5.2, retaining explicit formatting characters
    for c in pclass.iter_mut() {
        if matches!(*c, RLE | LRE | RLO | LRO | PDF) {
            *c = BN;
        }
    }
}

#[inline]
fn previous_valid_char(pcls: &[u8], mut index: isize, back_fence: isize) -> isize {
    if index == -1 || index == back_fence {
        return index;
    }
    index -= 1;
    while index > back_fence && pcls[index as usize] == BN {
        index -= 1;
    }
    index
}

#[inline]
fn next_valid_char(pcls: &[u8], mut index: isize, front_fence: isize) -> isize {
    if index == front_fence {
        return index;
    }
    index += 1;
    while index < front_fence && pcls[index as usize] == BN {
        index += 1;
    }
    index
}

/// An isolating run sequence: positions into the string, in order.
struct IsoRun {
    idx: Vec<usize>,
    sos: u8,
    eos: u8,
    e: i32,
}

impl IsoRun {
    #[inline]
    fn len(&self) -> isize {
        self.idx.len() as isize
    }
    #[inline]
    fn cls(&self, pcls: &[u8], j: isize) -> u8 {
        pcls[self.idx[j as usize]]
    }
    #[inline]
    fn set(&self, pcls: &mut [u8], j: isize, v: u8) {
        pcls[self.idx[j as usize]] = v;
    }
    fn next_valid(&self, pcls: &[u8], mut index: isize) -> isize {
        if index >= self.len() - 1 {
            return -1;
        }
        index += 1;
        while index < self.len() && self.cls(pcls, index) == BN {
            index += 1;
        }
        if index == self.len() { -1 } else { index }
    }
    fn prev_valid(&self, pcls: &[u8], mut index: isize) -> isize {
        if index <= 0 {
            return -1;
        }
        index -= 1;
        while index > -1 && self.cls(pcls, index) == BN {
            index -= 1;
        }
        index
    }
}

/// `resolveWeak`: W1-W7.
fn resolve_weak(r: &IsoRun, p: &mut [u8]) {
    let n = r.len();
    // W1
    for i in 0..n {
        if r.cls(p, i) == NSM {
            let j = r.prev_valid(p, i);
            let v = if j == -1 {
                r.sos
            } else if r.cls(p, j) >= LRI {
                ON
            } else {
                r.cls(p, j)
            };
            r.set(p, i, v);
        }
    }
    // W2
    for i in 0..n {
        if r.cls(p, i) == EN {
            let mut j = r.prev_valid(p, i);
            while j > -1 {
                let c = r.cls(p, j);
                if c == R || c == L || c == AL {
                    if c == AL {
                        r.set(p, i, AN);
                    }
                    break;
                }
                j = r.prev_valid(p, j);
            }
        }
    }
    // W3
    for i in 0..n {
        if r.cls(p, i) == AL {
            r.set(p, i, R);
        }
    }
    // W4
    for i in 0..n {
        let c = r.cls(p, i);
        if c == ES || c == CS {
            let b = r.prev_valid(p, i);
            let f = r.next_valid(p, i);
            if b > -1 && f > -1 {
                let (cb, cf) = (r.cls(p, b), r.cls(p, f));
                if cb == EN && cf == EN {
                    r.set(p, i, EN);
                } else if c == CS && cb == AN && cf == AN {
                    r.set(p, i, AN);
                }
            }
        }
    }
    // W5
    for i in 0..n {
        if r.cls(p, i) == ET {
            let mut j = i - 1;
            while j > -1 {
                let c = r.cls(p, j);
                if c == BN || c == ET {
                    j -= 1;
                    continue;
                } else if c == EN {
                    r.set(p, i, EN);
                } else {
                    break;
                }
                j -= 1;
            }
            if r.cls(p, i) == ET {
                let mut j = i + 1;
                while j < n {
                    let c = r.cls(p, j);
                    if c == BN || c == ET {
                        j += 1;
                        continue;
                    } else if c == EN {
                        r.set(p, i, EN);
                    } else {
                        break;
                    }
                    j += 1;
                }
            }
        }
    }
    // W6
    for i in 0..n {
        let c = r.cls(p, i);
        if c == ET || c == ES || c == CS || c == ON {
            if i > 0 && r.cls(p, i - 1) == BN {
                r.set(p, i - 1, ON);
            }
            if i + 1 < n && r.cls(p, i + 1) == BN {
                r.set(p, i + 1, ON);
            }
            r.set(p, i, ON);
        }
    }
    // W7
    for i in 0..n {
        if r.cls(p, i) == EN {
            let mut j = r.prev_valid(p, i);
            while j > -1 {
                let c = r.cls(p, j);
                if c == R || c == L {
                    if c == L {
                        r.set(p, i, L);
                    }
                    break;
                }
                j = r.prev_valid(p, j);
            }
            if r.sos == L && j == -1 {
                r.set(p, i, L);
            }
        }
    }
}

/// `computeBracketPairs`: (start, end) positions in the run, sorted by start.
fn compute_bracket_pairs(r: &IsoRun, s: &[u16]) -> Vec<(isize, isize)> {
    let n = r.idx.len();
    let mut open_stack = vec![0u16; n];
    let mut stack_index = vec![0isize; n];
    let mut top = n;
    let mut out = Vec::new();
    for i in 0..n {
        let ch = s[r.idx[i]];
        let ubv = bracket(ch);
        if ubv == 0 {
            continue;
        }
        if ubv >> 8 == 0 {
            top -= 1;
            let mut o = ch.wrapping_add_signed(i16::from((ubv & 0xff) as u8 as i8));
            // the canonical equivalents U+2329/232A and U+3008/3009
            if o == 0x232a {
                o = 0x3009;
            }
            open_stack[top] = o;
            stack_index[top] = i as isize;
        } else if ubv >> 8 == 1 {
            let c = if ch == 0x232a { 0x3009 } else { ch };
            for j in top..n {
                if c != open_stack[j] {
                    continue;
                }
                out.push((stack_index[j], i as isize));
                top = j + 1;
                break;
            }
        }
    }
    out.sort_unstable_by_key(|p| p.0);
    out
}

#[inline]
fn n0_type(a: u8) -> u8 {
    if a == AN || a == EN { R } else { a }
}

/// `resolveNeutrals`: N0-N2.
fn resolve_neutrals(r: &IsoRun, p: &mut [u8], s: &[u16]) {
    let n = r.len();
    for i in 0..n {
        let c = r.cls(p, i);
        if c >= LRI || c == B || c == S || c == WS {
            r.set(p, i, NI);
        }
    }

    // N0
    let pairs = compute_bracket_pairs(r, s);
    let e = embedding_direction(r.e);
    let o = embedding_direction(r.e + 1);
    for &(ps, pe) in &pairs {
        let mut flag_o = false;
        let mut j = ps + 1;
        while j < pe {
            let t = n0_type(r.cls(p, j));
            if t == e {
                r.set(p, ps, e);
                r.set(p, pe, e);
                break;
            } else if t == o {
                flag_o = true;
            }
            j += 1;
        }
        if j == pe && flag_o {
            let mut j = ps;
            while j >= 0 {
                let t = n0_type(r.cls(p, j));
                if t == o {
                    r.set(p, ps, o);
                    r.set(p, pe, o);
                    break;
                } else if t == e {
                    r.set(p, ps, e);
                    r.set(p, pe, e);
                    break;
                }
                j -= 1;
            }
            if j < 0 {
                r.set(p, ps, r.sos);
                r.set(p, pe, r.sos);
            }
        }
    }

    // N1
    for i in 0..n {
        if r.cls(p, i) != NI {
            continue;
        }
        let b = r.prev_valid(p, i);
        let l = if b == -1 {
            r.sos
        } else {
            match r.cls(p, b) {
                R | AN | EN => R,
                L => L,
                _ => continue,
            }
        };
        let mut j = r.next_valid(p, i);
        while j > -1 && r.cls(p, j) == NI {
            j = r.next_valid(p, j);
        }
        let rr = if j == -1 {
            j = n;
            r.eos
        } else {
            match r.cls(p, j) {
                R | AN | EN => R,
                L => L,
                _ => continue,
            }
        };
        if rr == l {
            let mut b = i;
            while b < j && b < n {
                r.set(p, b, rr);
                b += 1;
            }
        }
    }

    // N2
    let ed = embedding_direction(r.e);
    for i in 0..n {
        if r.cls(p, i) == NI {
            r.set(p, i, ed);
            if i > 0 && r.cls(p, i - 1) == BN {
                r.set(p, i - 1, ed);
            }
            if i + 1 < n && r.cls(p, i + 1) == BN {
                r.set(p, i + 1, ed);
            }
        }
    }
}

/// `resolveImplicit`: I1/I2 over the whole string.
fn resolve_implicit(pcls: &[u8], plevel: &mut [u16]) {
    for (&c, lv) in pcls.iter().zip(plevel.iter_mut()) {
        if c == BN {
            continue;
        }
        if (odd(*lv) && (c == L || c == EN || c == AN)) || (!odd(*lv) && c == R) {
            *lv = lv.wrapping_add(1);
        } else if !odd(*lv) && (c == EN || c == AN) {
            *lv = lv.wrapping_add(2);
        }
    }
}

#[inline]
fn is_l1_trailing(c: u8) -> bool {
    matches!(
        c,
        WS | FSI | LRI | RLI | PDI | LRE | RLE | LRO | RLO | PDF | BN
    )
}

/// `resolveResolved`: L1, over the original classes.
fn resolve_resolved(baselevel: u16, pcls: &[u8], plevel: &mut [u16]) {
    let n = pcls.len();
    for i in 0..n {
        let c = pcls[i];
        if c == B || c == S {
            let mut j = i as isize - 1;
            while i > 0 && j >= 0 && is_l1_trailing(pcls[j as usize]) {
                plevel[j as usize] = baselevel;
                j -= 1;
            }
            plevel[i] = baselevel;
        } else if matches!(c, LRE | RLE | LRO | RLO | PDF | BN) {
            plevel[i] = if i > 0 { plevel[i - 1] } else { baselevel };
        }
        if i == n - 1 && is_l1_trailing(c) {
            let mut j = i as isize;
            while j >= 0 && is_l1_trailing(pcls[j as usize]) {
                plevel[j as usize] = baselevel;
                j -= 1;
            }
        }
    }
}

/// `computeIsolatingRunsSet` (X10, BD13).
fn compute_isolating_runs(baselevel: u16, pcls: &[u8], plevel: &[u16]) -> Vec<IsoRun> {
    let n = pcls.len() as isize;
    struct Run {
        start: isize,
        end: isize,
        e: u16,
    }
    let mut runs: Vec<Run> = Vec::new();
    let mut run_start: isize = 0;
    while run_start < n {
        let mut run_end = next_valid_char(pcls, run_start, n);
        while run_end < n && plevel[run_end as usize] == plevel[run_start as usize] {
            run_end = next_valid_char(pcls, run_end, n);
        }
        run_end -= 1;
        runs.push(Run {
            start: run_start,
            end: run_end,
            e: plevel[run_start as usize],
        });
        run_start = next_valid_char(pcls, run_end, n);
    }
    let run_count = runs.len();
    // Wine reads pcls[runs[j].start] for runs an earlier sequence already took (start -1): an
    // out-of-bounds read, taken here as "not a PDI".
    let starts_with_pdi =
        |runs: &[Run], j: usize| runs[j].start >= 0 && pcls[runs[j].start as usize] == PDI;
    let is_isolate_initiator = |c: u8| c == RLI || c == LRI || c == FSI;

    let mut out = Vec::new();
    for i in 0..run_count {
        let mut k = i;
        if runs[k].start < 0 {
            continue;
        }
        let run_start = runs[k].start;
        let mut iso = IsoRun {
            idx: (runs[k].start..=runs[k].end).map(|x| x as usize).collect(),
            sos: 0,
            eos: 0,
            e: i32::from(runs[k].e),
        };
        let mut run_end = runs[k].end;
        if pcls[run_end as usize] == BN {
            run_end = previous_valid_char(pcls, run_end, runs[k].start);
        }
        while run_end < n && is_isolate_initiator(pcls[run_end as usize]) {
            let mut j = k + 1;
            loop {
                while j < run_count && !starts_with_pdi(&runs, j) {
                    j += 1;
                }
                if j < run_count && runs[i].e != runs[j].e {
                    j += 1;
                    continue;
                }
                break;
            }
            if j != run_count {
                iso.idx
                    .extend((runs[j].start..=runs[j].end).map(|x| x as usize));
                run_end = runs[j].end;
                if pcls[run_end as usize] == BN {
                    run_end = previous_valid_char(pcls, run_end, runs[i].start);
                }
                runs[j].start = -1;
                k = j;
            } else {
                run_end = n;
                break;
            }
        }

        let rs = run_start as usize;
        let type_fence = previous_valid_char(pcls, run_start, -1);
        let sos = if type_fence == -1 {
            baselevel.max(plevel[rs])
        } else {
            plevel[type_fence as usize].max(plevel[rs])
        };
        iso.sos = embedding_direction(i32::from(sos));
        if run_end == n {
            iso.eos = iso.sos;
        } else {
            let real_end = if pcls[run_end as usize] == BN {
                let r = previous_valid_char(pcls, run_end, run_start - 1);
                if r < run_start { run_start } else { r }
            } else {
                run_end
            };
            let re = real_end as usize;
            let type_fence = next_valid_char(pcls, run_end, n);
            let eos = if type_fence == n {
                baselevel.max(plevel[re])
            } else {
                plevel[type_fence as usize].max(plevel[re])
            };
            iso.eos = embedding_direction(i32::from(eos));
        }
        out.push(iso);
    }
    out
}

/// `BIDI_DetermineLevels`: the embedding level of every unit of `s` (`levels`) and the explicit
/// override in force at it (`overrides`: 0, or the overriding class L/R). Both slices must hold
/// `s.len()` entries; `levels` is zeroed first (Wine's callers pass zeroed arrays: B and BN
/// keep that zero until L1).
pub fn determine_levels(
    s: &[u16],
    state: &SCRIPT_STATE,
    control: &SCRIPT_CONTROL,
    levels: &mut [u16],
    overrides: &mut [u16],
) -> bool {
    let n = s.len();
    let levels = &mut levels[..n];
    let overrides = &mut overrides[..n];
    levels.fill(0);
    overrides.fill(0);
    if n == 0 {
        return true;
    }
    let baselevel = state.uBidiLevel();
    let mut chartype = vec![0u8; n];
    classify(s, &mut chartype, control);

    resolve_explicit(
        i32::from(baselevel),
        &mut chartype,
        levels,
        overrides,
        state.fOverrideDirection() != 0,
    );

    for run in compute_isolating_runs(baselevel, &chartype, levels) {
        resolve_weak(&run, &mut chartype);
        resolve_neutrals(&run, &mut chartype, s);
    }

    resolve_implicit(&chartype, levels);

    classify(s, &mut chartype, control);
    resolve_resolved(baselevel, &chartype, levels);
    true
}

/// `BIDI_GetStrengths`: [`BIDI_STRONG`], [`BIDI_WEAK`] or [`BIDI_NEUTRAL`] per unit.
pub fn get_strengths(s: &[u16], control: &SCRIPT_CONTROL, strength: &mut [u16]) -> bool {
    let legacy = control.fLegacyBidiClass() != 0;
    for (o, &ch) in strength.iter_mut().zip(s) {
        let mut t = direction(ch);
        if legacy && t == ES && (ch == u16::from(b'+') || ch == u16::from(b'-')) {
            t = NI;
        }
        *o = strength_of(t);
    }
    true
}

#[inline]
fn strength_of(t: u8) -> u16 {
    match t {
        L | LRE | LRO | R | AL | RLE | RLO => BIDI_STRONG,
        PDF | EN | ES | ET | AN | CS | BN => BIDI_WEAK,
        _ => BIDI_NEUTRAL,
    }
}

/// True when `ch`'s class can make a level differ from an even paragraph level: R, AL, AN and
/// the explicit embeddings, overrides and isolates. A string without any of them has every
/// level equal to an even base level (the itemizer's fast path relies on this).
#[inline]
#[must_use]
pub fn is_rtl_or_explicit(ch: u16) -> bool {
    matches!(
        direction(ch),
        R | AL | AN | RLO | RLE | LRO | LRE | PDF | LRI | RLI | FSI | PDI
    )
}

/// `reverse`: reverse `cch` indices.
fn reverse(idx: &mut [i32]) {
    idx.reverse();
}

/// `BIDI_ReorderV2lLevel(level, indices, levels, cch, fReverse)` with `cch = plevel.len()`
/// (`indices` holds at least as many entries).
pub fn reorder_v2l_level(level: i32, indices: &mut [i32], plevel: &[u8], reverse_: bool) -> i32 {
    let cch = plevel.len();
    let f_reverse = reverse_ || odd(level);
    let mut ich = 0usize;
    while ich < cch {
        let lv = i32::from(plevel[ich]);
        if lv < level {
            break;
        } else if lv > level {
            ich += reorder_v2l_level(level + 1, &mut indices[ich..], &plevel[ich..], f_reverse)
                as usize
                - 1;
        }
        ich += 1;
    }
    if f_reverse {
        reverse(&mut indices[..ich]);
    }
    ich as i32
}

/// `BIDI_ReorderL2vLevel`: the inverse permutation of [`reorder_v2l_level`].
pub fn reorder_l2v_level(level: i32, indices: &mut [i32], plevel: &[u8], reverse_: bool) -> i32 {
    let cch = plevel.len();
    let f_reverse = reverse_ || odd(level);
    let mut newlevel: isize = -1;
    let mut ich = 0usize;
    while ich < cch {
        let lv = i32::from(plevel[ich]);
        if lv < level {
            break;
        } else if lv > level {
            newlevel = ich as isize;
        }
        ich += 1;
    }
    if f_reverse {
        reverse(&mut indices[..ich]);
    }
    if newlevel >= 0 {
        ich = 0;
        while ich < cch {
            let lv = i32::from(plevel[ich]);
            if lv < level {
                break;
            } else if lv > level {
                ich += reorder_l2v_level(level + 1, &mut indices[ich..], &plevel[ich..], f_reverse)
                    as usize
                    - 1;
            }
            ich += 1;
        }
    }
    ich as i32
}
