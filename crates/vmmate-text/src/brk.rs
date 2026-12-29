// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/gdi32/uniscribe/breaking.c
//   Copyright 2011 CodeWeavers, Aric Stewart
// - dlls/gdi32/uniscribe/usp10.c
//   Copyright 2005 Steven Edwards for CodeWeavers
//   Copyright 2006 Hans Leidekker
//   Copyright 2010 CodeWeavers, Aric Stewart
//! ScriptBreak: Wine's `BREAK_line` (dlls/gdi32/uniscribe/breaking.c), its UAX #14 subset over
//! `wine_linebreak_table`, rule for rule. Wine reads one element outside its class array in three
//! rules at the string edges (LB15/LB17 past the end, LB16 before the start) and writes one past
//! the end in LB14 (OP last); here the read sees "no class" and the write is dropped.

use crate::tables::linebreak_data::{LINEBREAK_DATA, LINEBREAK_INDEX};
use crate::types::{E_FAIL, E_INVALIDARG, HRESULT, S_OK, SCRIPT_ANALYSIS, SCRIPT_LOGATTR};

// breaking.c's `enum breaking_types`
pub const B_BK: u8 = 1;
pub const B_CR: u8 = 2;
pub const B_LF: u8 = 3;
pub const B_CM: u8 = 4;
pub const B_SG: u8 = 5;
pub const B_GL: u8 = 6;
pub const B_CB: u8 = 7;
pub const B_SP: u8 = 8;
pub const B_ZW: u8 = 9;
pub const B_NL: u8 = 10;
pub const B_WJ: u8 = 11;
pub const B_JL: u8 = 12;
pub const B_JV: u8 = 13;
pub const B_JT: u8 = 14;
pub const B_H2: u8 = 15;
pub const B_H3: u8 = 16;
pub const B_XX: u8 = 17;
pub const B_OP: u8 = 18;
pub const B_CL: u8 = 19;
pub const B_CP: u8 = 20;
pub const B_QU: u8 = 21;
pub const B_NS: u8 = 22;
pub const B_EX: u8 = 23;
pub const B_SY: u8 = 24;
pub const B_IS: u8 = 25;
pub const B_PR: u8 = 26;
pub const B_PO: u8 = 27;
pub const B_NU: u8 = 28;
pub const B_AL: u8 = 29;
pub const B_ID: u8 = 30;
pub const B_IN: u8 = 31;
pub const B_HY: u8 = 32;
pub const B_BB: u8 = 33;
pub const B_BA: u8 = 34;
pub const B_SA: u8 = 35;
pub const B_AI: u8 = 36;
pub const B_B2: u8 = 37;
pub const B_HL: u8 = 38;
pub const B_CJ: u8 = 39;
pub const B_RI: u8 = 40;
pub const B_EB: u8 = 41;
pub const B_EM: u8 = 42;
pub const B_ZWJ: u8 = 43;
pub const B_AK: u8 = 44;
pub const B_AP: u8 = 45;
pub const B_AS: u8 = 46;
pub const B_VF: u8 = 47;
pub const B_VI: u8 = 48;
pub const B_HH: u8 = 49;

// enum breaking_class
const BR_R: u8 = 1; // mandatory
const BR_S: u8 = 2; // allowed
const BR_X: u8 = 3; // prohibited

/// The line-break class of a UTF-16 unit (`get_table_entry_32(wine_linebreak_table, ch)`).
#[inline]
#[must_use]
pub fn linebreak_class(ch: u16) -> u8 {
    let c = usize::from(ch);
    LINEBREAK_DATA[(usize::from(LINEBREAK_INDEX[c >> 6]) << 6) | (c & 63)]
}

/// `ScriptBreak(chars, chars.len(), sa, la)`: E_INVALIDARG when `la` is shorter than `chars`
/// (Wine: NULL), E_FAIL for an empty string. `sa` is unused, as in Wine.
pub fn script_break(chars: &[u16], _sa: &SCRIPT_ANALYSIS, la: &mut [SCRIPT_LOGATTR]) -> HRESULT {
    if la.len() < chars.len() {
        return E_INVALIDARG;
    }
    if chars.is_empty() {
        return E_FAIL;
    }
    break_line(chars, &mut la[..chars.len()]);
    S_OK
}

const STACK: usize = 256;

/// `BREAK_line`: `la` must hold `chars.len()` entries.
pub fn break_line(chars: &[u16], la: &mut [SCRIPT_LOGATTR]) {
    let n = chars.len();
    let mut sc = [0u8; STACK];
    let mut sb = [0u8; STACK];
    let (mut hc, mut hb) = (Vec::new(), Vec::new());
    let (cls, before): (&mut [u8], &mut [u8]) = if n <= STACK {
        (&mut sc[..n], &mut sb[..n])
    } else {
        hc.resize(n, 0);
        hb.resize(n, 0);
        (&mut hc, &mut hb)
    };
    break_line_with(chars, la, cls, before);
}

#[inline]
fn else_break(before: &mut [u8], i: usize, class: u8) {
    if let Some(b) = before.get_mut(i)
        && *b == 0
    {
        *b = class;
    }
}

#[allow(clippy::too_many_lines, reason = "one function per Wine function")]
fn break_line_with(chars: &[u16], la: &mut [SCRIPT_LOGATTR], cls: &mut [u8], before: &mut [u8]) {
    let n = chars.len();
    // Wine reads cls[-1] / cls[n] at the edges: no class there
    let at = |cls: &[u8], j: isize| -> u8 {
        if j >= 0 && (j as usize) < n {
            cls[j as usize]
        } else {
            0
        }
    };

    for i in 0..n {
        cls[i] = linebreak_class(chars[i]);
        before[i] = 0;
        let mut a = SCRIPT_LOGATTR(0);
        a.set_fCharStop(1);
        match cls[i] {
            B_BK | B_ZW | B_SP => a.set_fWhiteSpace(1),
            B_CM => a.set_fCharStop(0),
            _ => {}
        }
        la[i] = a;
    }

    // LB1
    for c in cls.iter_mut() {
        match *c {
            B_AI | B_SA | B_SG | B_XX => *c = B_AL,
            B_CJ => *c = B_NS,
            _ => {}
        }
    }

    // LB2 - LB3
    before[0] = BR_X;
    let mut i = 0usize;
    while i < n {
        match cls[i] {
            // LB4 - LB6
            B_CR if i + 1 < n && cls[i + 1] == B_LF => {
                else_break(before, i, BR_X);
                else_break(before, i + 1, BR_X);
            }
            B_CR | B_LF | B_NL | B_BK => {
                if i + 1 < n {
                    else_break(before, i + 1, BR_R);
                }
                else_break(before, i, BR_X);
            }
            // LB7
            B_SP => else_break(before, i, BR_X),
            B_ZW => {
                else_break(before, i, BR_X);
                // LB8
                while i + 1 < n && cls[i + 1] == B_SP {
                    i += 1;
                }
                else_break(before, i, BR_S);
            }
            _ => {}
        }
        i += 1;
    }

    // LB9 - LB10
    for i in 0..n {
        if cls[i] == B_CM {
            cls[i] = if i > 0 {
                match cls[i - 1] {
                    B_SP | B_BK | B_CR | B_LF | B_NL | B_ZW => B_AL,
                    c => c,
                }
            } else {
                B_AL
            };
        }
    }

    let mut i = 0usize;
    while i < n {
        match cls[i] {
            // LB11
            B_WJ => {
                else_break(before, i, BR_X);
                if i + 1 < n {
                    else_break(before, i + 1, BR_X);
                }
            }
            // LB12
            B_GL => {
                if i + 1 < n {
                    else_break(before, i + 1, BR_X);
                }
                // LB12a
                if i > 0 && !matches!(cls[i - 1], B_SP | B_BA | B_HY | B_HH) {
                    else_break(before, i, BR_X);
                }
            }
            // LB13
            B_CL | B_CP | B_EX | B_IS | B_SY => else_break(before, i, BR_X),
            // LB14
            B_OP => {
                while i + 1 < n && cls[i + 1] == B_SP {
                    else_break(before, i + 1, BR_X);
                    i += 1;
                }
                else_break(before, i + 1, BR_X);
            }
            // LB15
            B_QU => {
                let mut j = i as isize + 1;
                while j < n as isize - 1 && cls[j as usize] == B_SP {
                    j += 1;
                }
                if at(cls, j) == B_OP {
                    while j > i as isize {
                        else_break(before, j as usize, BR_X);
                        j -= 1;
                    }
                }
            }
            // LB16
            B_NS => {
                let mut j = i as isize - 1;
                while j > 0 && cls[j as usize] == B_SP {
                    j -= 1;
                }
                let c = at(cls, j);
                if c == B_CL || c == B_CP {
                    j += 1;
                    while j <= i as isize {
                        else_break(before, j as usize, BR_X);
                        j += 1;
                    }
                }
            }
            // LB17
            B_B2 => {
                let mut j = i + 1;
                while j < n && cls[j] == B_SP {
                    j += 1;
                }
                if at(cls, j as isize) == B_B2 {
                    while j > i {
                        else_break(before, j, BR_X);
                        j -= 1;
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }

    for i in 0..n {
        let c = cls[i];
        match c {
            // LB18
            B_SP => {
                if i + 1 < n {
                    else_break(before, i + 1, BR_S);
                }
            }
            // LB19
            B_QU => {
                else_break(before, i, BR_X);
                if i + 1 < n {
                    else_break(before, i + 1, BR_X);
                }
            }
            // LB20
            B_CB => {
                else_break(before, i, BR_S);
                if i + 1 < n {
                    else_break(before, i + 1, BR_S);
                }
            }
            // LB21
            B_BA | B_HY | B_HH | B_NS => else_break(before, i, BR_X),
            B_BB => {
                if i + 1 < n {
                    else_break(before, i + 1, BR_X);
                }
            }
            // LB21a
            B_HL => {
                if i + 2 < n && matches!(cls[i + 1], B_HY | B_HH | B_BA) {
                    else_break(before, i + 2, BR_X);
                }
            }
            // LB22
            B_IN if i > 0 && matches!(cls[i - 1], B_AL | B_HL | B_ID | B_IN | B_NU) => {
                else_break(before, i, BR_X)
            }
            _ => {}
        }

        if i + 1 < n {
            let d = cls[i + 1];
            let x = match (c, d) {
                // LB23
                (B_ID, B_PO) | (B_AL | B_HL, B_NU) | (B_NU, B_AL | B_HL) => true,
                // LB24
                (B_PR, B_ID | B_AL | B_HL) | (B_PO, B_AL | B_HL) => true,
                _ => false,
            };
            if x {
                else_break(before, i + 1, BR_X);
            }
            // LB25
            if matches!(
                (c, d),
                (B_CL | B_CP | B_NU, B_PO | B_PR)
                    | (B_PO | B_PR, B_OP | B_NU)
                    | (B_HY | B_IS | B_NU | B_SY, B_NU)
            ) {
                else_break(before, i + 1, BR_X);
            }
            // LB26
            if c == B_JL && matches!(d, B_JL | B_JV | B_H2 | B_H3) {
                else_break(before, i + 1, BR_X);
            }
            if matches!(c, B_JV | B_H2) && matches!(d, B_JV | B_JT) {
                else_break(before, i + 1, BR_X);
            }
            if matches!(c, B_JT | B_H3) && d == B_JT {
                else_break(before, i + 1, BR_X);
            }
            // LB27
            if matches!(c, B_JL | B_JV | B_JT | B_H2 | B_H3) && matches!(d, B_IN | B_PO) {
                else_break(before, i + 1, BR_X);
            }
            if c == B_PR && matches!(d, B_JL | B_JV | B_JT | B_H2 | B_H3) {
                else_break(before, i + 1, BR_X);
            }
            // LB28
            if matches!(c, B_AL | B_HL) && matches!(d, B_AL | B_HL) {
                else_break(before, i + 1, BR_X);
            }
            // LB29
            if c == B_IS && matches!(d, B_AL | B_HL) {
                else_break(before, i + 1, BR_X);
            }
            // LB30
            if matches!(c, B_AL | B_HL | B_NU) && d == B_OP {
                else_break(before, i + 1, BR_X);
            }
            if c == B_CP && matches!(d, B_AL | B_HL | B_NU) {
                else_break(before, i + 1, BR_X);
            }
            // LB30a
            if c == B_RI && d == B_RI {
                else_break(before, i + 1, BR_X);
            }
        }
    }

    // LB31
    for i in 1..n {
        else_break(before, i, BR_S);
    }

    for i in 0..n {
        if before[i] != BR_X {
            la[i].set_fSoftBreak(1);
            la[i].set_fWordStop(1);
        }
    }
}
