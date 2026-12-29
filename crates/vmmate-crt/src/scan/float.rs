// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! scanf's floating-point fields: Wine's `fpnum_parse` (dlls/msvcrt/string.c, Wine 11.0) read
//! through scanf's own stream (scanf.h `strtod_scanf_get` / `strtod_scanf_unget`), so the
//! characters taken, the one-character unget limit (a second unget is an error that fails the
//! field) and the field width are Wine's.
//!
//! The grammar is [`crate::num`]'s port of the same function over this stream; decimal values
//! are [`crate::num::strtod`]'s correctly rounded conversion of the digits the grammar kept
//! (passed to it as `0.DIGITSeDP`), hexadecimal ones Wine's `fpnum_double`.
//!
//! Wine's `hex2int` takes a `char`: a wide unit is read by its low byte (U+1234 is the digit 4).

use crate::fmt::Unit;

const WEOF: u32 = 0xffff;

/// Wine's `strtod_scanf_ctx` (`STRING`): `length` is the field's budget (negative: none),
/// `cur` the last unit read as an `int` (a narrow `char` sign-extends), 0 at the end.
pub(super) struct Stream<C> {
    pub s: *const C,
    pub file: usize,
    pub length: i32,
    pub read: i32,
    pub cur: i32,
    pub unget: i32,
    pub err: bool,
}

impl<C: Unit> Stream<C> {
    /// `strtod_scanf_get`: the unit as a `wchar_t`, WEOF at the end.
    unsafe fn get(&mut self) -> u32 {
        self.cur = 0;
        if self.length == 0 {
            return WEOF;
        }
        if self.unget != 0 {
            self.cur = self.unget;
            self.unget = 0;
        } else {
            // SAFETY: the caller's input; the budget bounds a bounded input, the NUL any other.
            let c = unsafe { *self.s.add(self.file) }.code();
            self.file += 1;
            self.cur = if C::WIDE {
                c as i32
            } else {
                i32::from(c as u8 as i8)
            };
            if self.cur == 0 {
                return WEOF;
            }
        }
        if self.length > 0 {
            self.length -= 1;
        }
        self.read += 1;
        u32::from(self.cur as u16)
    }

    /// `strtod_scanf_unget`: one unit back; a second one, or one after the end, is an error.
    fn unget(&mut self) {
        if self.length >= 0 {
            self.length += 1;
        }
        self.read -= 1;
        if self.unget != 0 || self.cur == 0 {
            self.err = true;
            return;
        }
        self.unget = self.cur;
    }
}

/// Wine's rounding state of a truncated mantissa (`enum fpmod`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Round {
    Zero,
    Down,
    Even,
    Up,
}

enum Fp {
    None,
    Zero(bool),
    Inf(bool),
    Nan(bool),
    Hex(bool, i32, u64, Round),
    /// sign, decimal point position (value = 0.DIGITS * 10^dp)
    Dec(bool, i32),
}

/// Kept significant digits; a non-zero digit after them is one sticky digit (as num).
const MAX_DIGITS: usize = 800;
/// `0.`, the digits, `e`, a sign and ten exponent digits, the NUL.
const TEXT: usize = 2 + MAX_DIGITS + 1 + 2 + 10 + 1;

/// The kept digits, written in place after `0.` in the text handed to `num::strtod`.
struct Digits {
    t: core::mem::MaybeUninit<[u8; TEXT]>,
    n: usize,
}

impl Digits {
    fn at(&mut self, i: usize) -> *mut u8 {
        self.t.as_mut_ptr().cast::<u8>().wrapping_add(i)
    }
    fn push(&mut self, c: u32) {
        if self.n < MAX_DIGITS {
            // SAFETY: inside the text.
            unsafe { self.at(2 + self.n).write(c as u8) };
            self.n += 1;
        } else if c != 0x30 {
            // SAFETY: the sticky digit's slot.
            unsafe { self.at(2 + MAX_DIGITS).write(b'1') };
            self.n = MAX_DIGITS + 1;
        }
    }
    fn last(&mut self) -> u8 {
        // SAFETY: n > 0: a written digit.
        unsafe { self.at(2 + self.n - 1).read() }
    }

    /// The correctly rounded 0.DIGITS * 10^dp (n > 0).
    fn value(&mut self, dp: i32) -> f64 {
        let mut tail = [0u8; 13];
        tail[0] = b'e';
        let mut k = 1;
        if dp < 0 {
            tail[k] = b'-';
            k += 1;
        }
        let mut v = dp.unsigned_abs();
        let mut tmp = [0u8; 10];
        let mut t = 0;
        loop {
            tmp[t] = b'0' + (v % 10) as u8;
            t += 1;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        while t > 0 {
            t -= 1;
            tail[k] = tmp[t];
            k += 1;
        }
        k += 1;
        let p = self.at(0);
        // SAFETY: "0.", the n <= 801 digits already in place, then at most 13 bytes of
        // exponent and NUL: inside the text; num::strtod reads the NUL-terminated ASCII.
        unsafe {
            p.write(b'0');
            p.add(1).write(b'.');
            core::ptr::copy_nonoverlapping(tail.as_ptr(), p.add(2 + self.n), k);
            crate::num::strtod(p.cast_const(), b'.', false, || true).map_or(0.0, |r| r.value)
        }
    }
}

fn hex2int(c: u32) -> Option<u32> {
    let c = c & 0xff;
    match c {
        0x30..=0x39 => Some(c - 0x30),
        0x61..=0x66 => Some(c - 0x61 + 10),
        0x41..=0x46 => Some(c - 0x41 + 10),
        _ => None,
    }
}

fn is_digit(c: u32) -> bool {
    (0x30..=0x39).contains(&c)
}

/// Wine's exponent digits: saturate at INT_MAX.
fn exp_digit(e: i32, c: u32) -> i32 {
    let v = (c - 0x30) as i32;
    if e > i32::MAX / 10 || e * 10 > i32::MAX - v {
        i32::MAX
    } else {
        e * 10 + v
    }
}

/// Wine's saturating `exp += e`.
fn add_exp(exp: i32, e: i32) -> i32 {
    if e < 0 && exp < i32::MIN - e {
        i32::MIN
    } else if e > 0 && exp > i32::MAX - e {
        i32::MAX
    } else {
        exp + e
    }
}

/// A dropped hexadecimal digit (Wine: the state follows the last non-zero one).
fn hex_round(round: Round, val: u32) -> Round {
    if val == 0 && round == Round::Zero {
        round
    } else if val < 8 {
        Round::Down
    } else if val == 8 && round == Round::Zero {
        Round::Even
    } else {
        Round::Up
    }
}

/// Wine's `fpnum_double` for a finite hexadecimal number: m * 2^exp, the dropped bits' state.
fn fpnum_double(sign: bool, mut exp: i32, mut m: u64, mut r: Round) -> f64 {
    const MANT: i32 = 53;
    const EXPB: i32 = 11;
    let signed = |v: f64| if sign { -v } else { v };
    if m == 0 || exp < -(1 << EXPB) {
        return signed(0.0);
    }
    if exp > 1 << EXPB {
        return signed(f64::INFINITY);
    }
    exp += MANT - 1;
    while m < 1u64 << (MANT - 1) {
        m <<= 1;
        exp -= 1;
    }
    while m >= 1u64 << MANT {
        if m & 1 != 0 || r != Round::Zero {
            r = if m & 1 == 0 {
                Round::Down
            } else if r == Round::Zero {
                Round::Even
            } else {
                Round::Up
            };
        }
        m >>= 1;
        exp += 1;
    }
    exp += (1 << (EXPB - 1)) - 1;
    let step = |m: u64, r: Round| {
        if m & 1 != 0 && r == Round::Zero {
            Round::Even
        } else if m & 1 != 0 {
            Round::Up
        } else if r != Round::Zero {
            Round::Down
        } else {
            r
        }
    };
    if exp <= 0 {
        r = step(m, r);
        m >>= 1;
    }
    while m != 0 && exp < 0 {
        r = step(m, r);
        m >>= 1;
        exp += 1;
    }
    if r == Round::Up || (r == Round::Even && m & 1 != 0) {
        m += 1;
        if m == 1u64 << (MANT - 1) {
            exp += 1;
        } else if m >= 1u64 << MANT {
            exp += 1;
            m >>= 1;
        }
    }
    if exp >= (1 << EXPB) - 1 {
        return signed(f64::INFINITY);
    }
    if m == 0 || exp < 0 {
        return signed(0.0);
    }
    f64::from_bits(
        (u64::from(sign) << 63) | ((exp as u64) << (MANT - 1)) | (m & ((1u64 << (MANT - 1)) - 1)),
    )
}

/// Wine's `fpnum_parse16` (after "0x").
unsafe fn parse16<C: Unit>(c: &mut Stream<C>, sign: bool, dpc: u32) -> Fp {
    let (mut found_digit, mut found_dp) = (false, false);
    let mut round = Round::Zero;
    let mut m: u64 = 0;
    let mut exp: i32 = 0;
    // SAFETY: (whole body) the stream's input.
    unsafe {
        let mut nch = c.get();
        while m < u64::MAX / 16 {
            let Some(val) = hex2int(nch) else { break };
            found_digit = true;
            nch = c.get();
            m = m * 16 + u64::from(val);
        }
        while let Some(val) = hex2int(nch) {
            nch = c.get();
            exp = exp.wrapping_add(4);
            round = hex_round(round, val);
        }
        if nch == dpc {
            found_dp = true;
            nch = c.get();
        } else if !found_digit {
            if nch != WEOF {
                c.unget();
            }
            c.unget();
            return Fp::None;
        }
        while m <= u64::MAX / 16 {
            let Some(val) = hex2int(nch) else { break };
            found_digit = true;
            nch = c.get();
            m = m * 16 + u64::from(val);
            exp = exp.wrapping_sub(4);
        }
        while let Some(val) = hex2int(nch) {
            nch = c.get();
            round = hex_round(round, val);
        }
        if !found_digit {
            if nch != WEOF {
                c.unget();
            }
            if found_dp {
                c.unget();
            }
            c.unget();
            return Fp::None;
        }
        if nch == u32::from(b'p') || nch == u32::from(b'P') {
            let mut found_sign = false;
            let (mut e, mut s) = (0i32, 1i32);
            nch = c.get();
            if nch == u32::from(b'-') {
                found_sign = true;
                s = -1;
                nch = c.get();
            } else if nch == u32::from(b'+') {
                found_sign = true;
                nch = c.get();
            }
            if is_digit(nch) {
                while is_digit(nch) {
                    e = exp_digit(e, nch);
                    nch = c.get();
                }
                if nch != WEOF {
                    c.unget();
                }
                exp = add_exp(exp, e * s);
            } else {
                if nch != WEOF {
                    c.unget();
                }
                if found_sign {
                    c.unget();
                }
                c.unget();
            }
        }
    }
    Fp::Hex(sign, exp, m, round)
}

/// Wine's `fpnum_parse_bnum` grammar (`ucrt`: `_MSVCR_VER` >= 140, infinity, nan and
/// hexadecimal); the significant decimal digits go to `dig`.
unsafe fn grammar<C: Unit>(c: &mut Stream<C>, dpc: u32, ucrt: bool, dig: &mut Digits) -> Fp {
    let (mut found_digit, mut found_dp, mut found_sign) = (false, false, false);
    let mut sign = false;
    let mut dp: i32 = 0;
    // SAFETY: (whole body) the stream's input.
    unsafe {
        let mut nch = c.get();
        if nch == u32::from(b'-') {
            found_sign = true;
            sign = true;
            nch = c.get();
        } else if nch == u32::from(b'+') {
            found_sign = true;
            nch = c.get();
        }
        if ucrt {
            let lower = |c: u32| {
                if (0x41..=0x5a).contains(&c) {
                    c + 32
                } else {
                    c
                }
            };
            let word: Option<&[u8]> = match lower(nch) {
                0x69 => Some(b"infinity"),
                0x6e => Some(b"nan"),
                _ => None,
            };
            if let Some(w) = word {
                let mut matched = 0usize;
                while nch != WEOF && matched < w.len() && lower(nch) == u32::from(w[matched]) {
                    nch = c.get();
                    matched += 1;
                }
                let keep = if matched >= 8 {
                    8
                } else if matched >= 3 {
                    3
                } else {
                    0
                };
                if nch != WEOF {
                    c.unget();
                }
                while matched > keep {
                    c.unget();
                    matched -= 1;
                }
                if keep != 0 {
                    return if w.len() == 8 {
                        Fp::Inf(sign)
                    } else {
                        Fp::Nan(sign)
                    };
                } else if found_sign {
                    c.unget();
                }
                return Fp::None;
            }
            if nch == 0x30 {
                found_digit = true;
                nch = c.get();
                if nch == u32::from(b'x') || nch == u32::from(b'X') {
                    return parse16(c, sign, dpc);
                }
            }
        }
        while nch == 0x30 {
            found_digit = true;
            nch = c.get();
        }
        while is_digit(nch) {
            found_digit = true;
            dig.push(nch);
            nch = c.get();
            dp = dp.wrapping_add(1);
        }
        if nch == dpc {
            found_dp = true;
            nch = c.get();
        }
        if nch == 0x30 && dig.n == 0 {
            found_digit = true;
            while nch == 0x30 {
                nch = c.get();
                dp = dp.wrapping_sub(1);
            }
        }
        while is_digit(nch) {
            found_digit = true;
            dig.push(nch);
            nch = c.get();
        }
        if !found_digit {
            if nch != WEOF {
                c.unget();
            }
            if found_dp {
                c.unget();
            }
            if found_sign {
                c.unget();
            }
            return Fp::None;
        }
        if matches!(nch, 0x65 | 0x45 | 0x64 | 0x44) {
            let (mut e, mut s) = (0i32, 1i32);
            nch = c.get();
            if nch == u32::from(b'-') {
                found_sign = true;
                s = -1;
                nch = c.get();
            } else if nch == u32::from(b'+') {
                found_sign = true;
                nch = c.get();
            } else {
                found_sign = false;
            }
            if is_digit(nch) {
                while is_digit(nch) {
                    e = exp_digit(e, nch);
                    nch = c.get();
                }
                if nch != WEOF {
                    c.unget();
                }
                dp = add_exp(dp, e * s);
            } else {
                if nch != WEOF {
                    c.unget();
                }
                if found_sign {
                    c.unget();
                }
                c.unget();
            }
        } else if nch != WEOF {
            c.unget();
        }
    }
    while dig.n > 0 && dig.n <= MAX_DIGITS && dig.last() == b'0' {
        dig.n -= 1;
    }
    if dig.n == 0 {
        return Fp::Zero(sign);
    }
    Fp::Dec(sign, dp)
}

/// `fpnum_parse` then `fpnum_double` over the stream: the field's value (its errno is dropped,
/// as scanf drops it). `dp` is the locale's decimal point, `ucrt` ucrtbase's grammar.
///
/// # Safety
/// The stream's input is readable up to its budget or its NUL.
pub(super) unsafe fn parse<C: Unit>(c: &mut Stream<C>, dp: u8, ucrt: bool) -> f64 {
    let mut dig = Digits {
        t: core::mem::MaybeUninit::uninit(),
        n: 0,
    };
    // SAFETY: the caller's stream.
    match unsafe { grammar(c, u32::from(dp), ucrt, &mut dig) } {
        Fp::None | Fp::Zero(false) => 0.0,
        Fp::Zero(true) => -0.0,
        Fp::Inf(neg) => {
            if neg {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            }
        }
        Fp::Nan(neg) => f64::from_bits(if neg { u64::MAX } else { u64::MAX >> 1 }),
        Fp::Hex(neg, e, m, r) => fpnum_double(neg, e, m, r),
        Fp::Dec(neg, dp) => {
            let v = dig.value(dp);
            if neg { -v } else { v }
        }
    }
}
