// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! Number parsing (docs/designs/crt-complete.md): the CRTs' `strtod` family and the
//! `strtol` family, narrow and wide, with Wine's grammar step for step (dlls/msvcrt/string.c
//! `fpnum_parse_bnum`, `fpnum_parse16`, `_strtoi64_l`, `_strtoui64_l`; wcs.c `_wcstod_l`,
//! `_wcstoi64_l`), so the end pointer, the errno and every quirk are Wine's: the characters are
//! read as Wine reads them (a narrow `char` is signed and widened, so byte 0xff reads as WEOF;
//! a NUL is WEOF and is never stepped over).
//!
//! The decimal value is correctly rounded (what Windows' UCRT does and what Wine's big-number
//! parse gives for every input short of its 1152-digit buffer): the significant digits are
//! collected and handed to core's `f64` parser (Eisel-Lemire with an exact fallback, no
//! allocation). Hexadecimal floats (ucrtbase only) use Wine's own `fpnum_double`, which is exact
//! for them.
//!
//! Declined (None: the export forwards to Wine): a character outside ASCII where Wine would ask
//! the locale (leading white space, and in the integer parsers a digit position outside "C"),
//! and an uppercase `I` in a narrow integer outside "C" (Turkish case mapping).

/// Wine's WEOF as the parsers see it (a NUL, or a char/wchar_t that widens to 0xffff).
const WEOF: u32 = 0xffff;

/// One code unit as Wine's `strtod_str_get` returns it: a narrow `char` is signed, so it
/// sign-extends into `wchar_t`.
pub trait NumUnit: Copy {
    const WIDE: bool;
    fn wchar(self) -> u32;
    /// The unit as the integer parsers and the white-space test read it (narrow: unsigned).
    fn plain(self) -> u32;
}
impl NumUnit for u8 {
    const WIDE: bool = false;
    fn wchar(self) -> u32 {
        u32::from(self as i8 as i16 as u16)
    }
    fn plain(self) -> u32 {
        u32::from(self)
    }
}
impl NumUnit for u16 {
    const WIDE: bool = true;
    fn wchar(self) -> u32 {
        u32::from(self)
    }
    fn plain(self) -> u32 {
        u32::from(self)
    }
}

/// A parse: the value, the units consumed from the start of the string (0: no conversion, the
/// end pointer is the string itself) and the errno to set (0: none).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Parsed<T> {
    pub value: T,
    pub end: usize,
    pub err: i32,
}

pub const ERANGE: i32 = 34;
pub const EILSEQ: i32 = 42;

struct Cur<C> {
    s: *const C,
    p: usize,
}

impl<C: NumUnit> Cur<C> {
    /// Wine's get: WEOF on the terminator without stepping, else the unit and a step.
    #[inline]
    unsafe fn get(&mut self) -> u32 {
        // SAFETY: the caller's NUL-terminated string; p never passes its terminator.
        let raw = unsafe { *self.s.add(self.p) };
        if raw.plain() == 0 {
            return WEOF;
        }
        self.p += 1;
        raw.wchar()
    }
    #[inline]
    fn unget(&mut self) {
        self.p = self.p.wrapping_sub(1);
    }
}

/// The CRT's leading white space: ASCII \t..\r and space; None when a unit outside ASCII
/// stands there and the answer would be the locale's (narrow outside "C", wide always).
unsafe fn skip_space<C: NumUnit>(s: *const C, c_ctype: &impl Fn() -> bool) -> Option<usize> {
    let mut i = 0;
    loop {
        // SAFETY: the caller's NUL-terminated string.
        let c = unsafe { *s.add(i) }.plain();
        match c {
            0x09..=0x0d | 0x20 => i += 1,
            0x80.. if C::WIDE || !c_ctype() => return None,
            _ => return Some(i),
        }
    }
}

/// Wine's rounding state of a truncated mantissa (`enum fpmod`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Round {
    Zero,
    Down,
    Even,
    Up,
}

/// Wine's `fpnum_double` for a finite number: sign, m * 2^exp, rounding state of the dropped
/// bits.
fn fpnum_double(sign: bool, mut exp: i32, mut m: u64, mut r: Round) -> (f64, i32) {
    const MANT: i32 = 53;
    const EXPB: i32 = 11;
    let signed = |v: f64| if sign { -v } else { v };
    if m == 0 {
        return (signed(0.0), 0);
    }
    if exp > 1 << EXPB {
        return (signed(f64::INFINITY), ERANGE);
    }
    if exp < -(1 << EXPB) {
        return (signed(0.0), ERANGE);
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
        return (signed(f64::INFINITY), ERANGE);
    }
    if m == 0 || exp < 0 {
        return (signed(0.0), ERANGE);
    }
    let bits =
        (u64::from(sign) << 63) | ((exp as u64) << (MANT - 1)) | (m & ((1u64 << (MANT - 1)) - 1));
    (f64::from_bits(bits), 0)
}

/// Wine's `hex2int(char c)`: a `wchar_t` truncates to its low byte (wide U+1234 reads as '4').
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

/// What the grammar found.
enum Fp {
    /// no conversion (Wine's `fpnum(0, 0, 0, 0)`: +0 and the start)
    None,
    Zero(bool),
    Inf(bool),
    Nan(bool),
    Hex(bool, i32, u64, Round),
    /// sign, decimal point position `dp` (value = 0.DIGITS * 10^dp)
    Dec(bool, i32),
}

/// The most significant digits kept; any non-zero digit after them is one sticky digit.
/// Exact rounding of a double needs at most 768 significant digits.
const MAX_DIGITS: usize = 800;

struct Digits {
    /// the first `n` bytes are written (no zeroing: a call should not pay for 800 bytes)
    d: core::mem::MaybeUninit<[u8; MAX_DIGITS + 1]>,
    n: usize,
    /// the first 19 digits as an integer (the fast path)
    mant: u64,
}

impl Digits {
    fn new() -> Self {
        Digits {
            d: core::mem::MaybeUninit::uninit(),
            n: 0,
            mant: 0,
        }
    }
    fn at(&mut self, i: usize) -> *mut u8 {
        self.d.as_mut_ptr().cast::<u8>().wrapping_add(i)
    }
    fn push(&mut self, c: u32) {
        if self.n < 19 {
            self.mant = self.mant * 10 + u64::from(c - 0x30);
        }
        if self.n < MAX_DIGITS {
            // SAFETY: inside the buffer.
            unsafe { self.at(self.n).write(c as u8) };
            self.n += 1;
        } else if c != 0x30 {
            // SAFETY: the sticky digit's slot.
            unsafe { self.at(MAX_DIGITS).write(b'1') };
            self.n = MAX_DIGITS + 1;
        }
    }
    fn last(&mut self) -> u8 {
        // SAFETY: n > 0: a written digit.
        unsafe { self.at(self.n - 1).read() }
    }
    fn digits(&self) -> &[u8] {
        // SAFETY: the first n bytes are written.
        unsafe { core::slice::from_raw_parts(self.d.as_ptr().cast::<u8>(), self.n) }
    }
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

/// Wine's `fpnum_parse16` (after "0x").
unsafe fn parse16<C: NumUnit>(c: &mut Cur<C>, sign: bool, dpc: u32) -> Fp {
    let (mut found_digit, mut found_dp) = (false, false);
    let mut round = Round::Zero;
    let mut m: u64 = 0;
    let mut exp: i32 = 0;
    // SAFETY: (whole body) the cursor's string.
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
                if nch != WEOF && !is_digit(nch) {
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

/// Wine's `fpnum_parse_bnum` grammar; the significant decimal digits go to `dig`.
unsafe fn grammar<C: NumUnit>(c: &mut Cur<C>, dpc: u32, ucrt: bool, dig: &mut Digits) -> Fp {
    let (mut found_digit, mut found_dp, mut found_sign) = (false, false, false);
    let mut sign = false;
    let mut dp: i32 = 0;
    // SAFETY: (whole body) the cursor's string.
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
        if dig.n < 19 {
            dig.mant /= 10;
        }
    }
    if dig.n == 0 {
        return Fp::Zero(sign);
    }
    Fp::Dec(sign, dp)
}

/// The correctly rounded double of 0.DIGITS * 10^dp: Clinger's exact case (at most 15
/// digits, a power of ten below 10^23: one correctly rounded multiply or divide), else core's
/// parser on the digits (Eisel-Lemire, then an exact big-decimal fallback).
fn dec_to_f64(dig: &Digits, dp: i32) -> f64 {
    const P10: [f64; 23] = [
        1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
        1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
    ];
    let n = dig.n;
    let e = i64::from(dp.clamp(-1_000_000, 1_000_000)) - n as i64;
    if n <= 15 && (-22..=22).contains(&e) {
        let m = dig.mant as f64;
        return if e >= 0 {
            m * P10[e as usize]
        } else {
            m / P10[(-e) as usize]
        };
    }
    let mut buf = core::mem::MaybeUninit::<[u8; MAX_DIGITS + 16]>::uninit();
    let b = buf.as_mut_ptr().cast::<u8>();
    // SAFETY: n <= MAX_DIGITS + 1 digits, then 'e', a sign and at most 8 exponent digits, all
    // inside the buffer; only the written prefix is read.
    let s = unsafe {
        core::ptr::copy_nonoverlapping(dig.digits().as_ptr(), b, n);
        b.add(n).write(b'e');
        let mut k = n + 1;
        if e < 0 {
            b.add(k).write(b'-');
            k += 1;
        }
        let mut v = e.unsigned_abs();
        let mut tmp = [0u8; 20];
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
            b.add(k).write(tmp[t]);
            k += 1;
        }
        core::str::from_utf8_unchecked(core::slice::from_raw_parts(b, k))
    };
    s.parse::<f64>().unwrap_or(0.0)
}

/// `strtod`/`wcstod` (`_strtod_l`/`_wcstod_l` after the NULL check): `dp` is the locale's
/// decimal point (an ASCII character), `ucrt` ucrtbase's grammar (infinity, nan, hexadecimal),
/// `c_ctype` whether the locale's LC_CTYPE is "C" (narrow white space outside ASCII).
///
/// # Safety
/// `s` is a NUL-terminated string.
pub unsafe fn strtod<C: NumUnit>(
    s: *const C,
    dp: u8,
    ucrt: bool,
    c_ctype: impl Fn() -> bool,
) -> Option<Parsed<f64>> {
    // SAFETY: the caller's string.
    let beg = unsafe { skip_space(s, &c_ctype)? };
    let mut c = Cur { s, p: beg };
    let mut dig = Digits::new();
    // SAFETY: as above.
    let fp = unsafe { grammar(&mut c, u32::from(dp), ucrt, &mut dig) };
    // Wine's ungets stay inside the parsed text; a cursor at or before the start is no conversion
    let end = if c.p.wrapping_sub(beg) as isize <= 0 {
        0
    } else {
        c.p
    };
    let (value, err) = match fp {
        Fp::None => (0.0, 0),
        Fp::Zero(neg) => (if neg { -0.0 } else { 0.0 }, 0),
        Fp::Inf(neg) => (
            if neg {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            },
            0,
        ),
        Fp::Nan(neg) => (
            f64::from_bits(if neg { u64::MAX } else { u64::MAX >> 1 }),
            0,
        ),
        Fp::Hex(neg, e, m, r) => fpnum_double(neg, e, m, r),
        Fp::Dec(neg, dp) => {
            let v = dec_to_f64(&dig, dp);
            let err = if v == 0.0 || v.is_infinite() {
                ERANGE
            } else {
                0
            };
            (if neg { -v } else { v }, err)
        }
    };
    Some(Parsed { value, end, err })
}

/// ucrtbase's `strtof`/`wcstof` (`_strtof_l`): Wine's strtod, then the float conversion
/// (double rounding, as Wine); ERANGE when a finite non-zero double becomes 0 or infinity.
///
/// # Safety
/// As [`strtod`].
pub unsafe fn strtof<C: NumUnit>(
    s: *const C,
    dp: u8,
    c_ctype: impl Fn() -> bool,
) -> Option<Parsed<f32>> {
    // SAFETY: the caller's contract.
    unsafe { strtof_with(s, dp, true, c_ctype) }
}

/// [`strtof`] with the strtod grammar of the DLL (`ucrt` false: msvcr120's `_strtof_l`, the
/// same conversion over the grammar without infinity, nan and hexadecimal).
///
/// # Safety
/// As [`strtod`].
pub unsafe fn strtof_with<C: NumUnit>(
    s: *const C,
    dp: u8,
    ucrt: bool,
    c_ctype: impl Fn() -> bool,
) -> Option<Parsed<f32>> {
    // SAFETY: the caller's string.
    let d = unsafe { strtod(s, dp, ucrt, c_ctype)? };
    let f = d.value as f32;
    let mut err = d.err;
    if d.value != 0.0 && d.value.is_finite() && (f == 0.0 || !f.is_finite()) {
        err = ERANGE;
    }
    Some(Parsed {
        value: f,
        end: d.end,
        err,
    })
}

/// Wine's `_strtoi64_l` (`signed`) or `_strtoui64_l` after its parameter checks: the 64-bit
/// result, the end and the ERANGE raised on the way (the 32-bit exports clamp it after).
///
/// `c_ctype`: the locale's LC_CTYPE is "C". Outside it a narrow digit position holding a byte
/// outside ASCII or an uppercase I is declined (the locale's `_tolower_l` decides it). Wide
/// strings decline a unit outside ASCII at a digit position (Wine's `wctoint` reads Unicode
/// digits).
///
/// # Safety
/// `s` is a NUL-terminated string; `base` is 0 or 2..=36.
pub unsafe fn strtoi<C: NumUnit>(
    s: *const C,
    base: u32,
    signed: bool,
    c_ctype: impl Fn() -> bool,
) -> Option<Parsed<u64>> {
    // SAFETY: the caller's string.
    let mut i = unsafe { skip_space(s, &c_ctype)? };
    // SAFETY: indexes up to the terminator.
    let at = |i: usize| unsafe { *s.add(i) }.plain();
    let mut err = 0;
    // Wine's _tolower_l of a narrow byte outside ASCII: a negative char, so the multibyte path,
    // EILSEQ, and (in "C") no letter or digit
    let lower = |c: u32, err: &mut i32| -> Option<u32> {
        if c >= 0x80 && (C::WIDE || !c_ctype()) {
            return None;
        }
        if c >= 0x80 {
            *err = EILSEQ;
            return Some(c);
        }
        if c == u32::from(b'I') && !C::WIDE && !c_ctype() {
            return None;
        }
        Some(if (0x41..=0x5a).contains(&c) {
            c + 32
        } else {
            c
        })
    };
    let mut base = base;
    let mut negative = false;
    if at(i) == u32::from(b'-') {
        negative = true;
        i += 1;
    } else if at(i) == u32::from(b'+') {
        i += 1;
    }
    if (base == 0 || base == 16) && at(i) == 0x30 {
        let x = at(i + 1);
        let lx = if C::WIDE {
            match x {
                0x58 | 0x78 => 0x78,
                _ => 0,
            }
        } else {
            lower(x, &mut err)?
        };
        if lx == 0x78 {
            base = 16;
            i += 2;
        }
    }
    if base == 0 {
        base = if at(i) == 0x30 { 8 } else { 10 };
    }
    let mut got_digit = false;
    let mut ret: u64 = 0;
    let b = u64::from(base);
    loop {
        let c = at(i);
        if c == 0 {
            break;
        }
        let cur = lower(c, &mut err)?;
        let v = if is_digit(cur) {
            if cur >= 0x30 + base {
                break;
            }
            u64::from(cur - 0x30)
        } else {
            if cur < 0x61 || cur >= 0x61 + base - 10 {
                break;
            }
            u64::from(cur - 0x61 + 10)
        };
        got_digit = true;
        i += 1;
        if signed {
            let (r, bi, vi) = (ret as i64, b as i64, v as i64);
            if !negative && (r > i64::MAX / bi || r * bi > i64::MAX - vi) {
                ret = i64::MAX as u64;
                err = ERANGE;
            } else if negative && (r < i64::MIN / bi || r * bi < i64::MIN + vi) {
                ret = i64::MIN as u64;
                err = ERANGE;
            } else if negative {
                ret = (r * bi - vi) as u64;
            } else {
                ret = (r * bi + vi) as u64;
            }
        } else if ret > u64::MAX / b || ret * b > u64::MAX - v {
            ret = u64::MAX;
            err = ERANGE;
        } else {
            ret = ret * b + v;
        }
    }
    if !signed && negative {
        ret = ret.wrapping_neg();
    }
    Some(Parsed {
        value: ret,
        end: if got_digit { i } else { 0 },
        err,
    })
}

/// Wine's 32-bit clamps after `_strtoi64_l`: `strtol` (LONG range) and `strtoul` (ULONG_MAX
/// above, 1 below -ULONG_MAX), both raising ERANGE.
pub fn clamp_long(p: Parsed<u64>, unsigned: bool) -> Parsed<u32> {
    let v = p.value as i64;
    let (value, err) = if unsigned {
        if v > i64::from(u32::MAX) {
            (u32::MAX, ERANGE)
        } else if v < -i64::from(u32::MAX) {
            (1, ERANGE)
        } else {
            (v as u32, p.err)
        }
    } else if v > i64::from(i32::MAX) {
        (i32::MAX as u32, ERANGE)
    } else if v < i64::from(i32::MIN) {
        (i32::MIN as u32, ERANGE)
    } else {
        (v as i32 as u32, p.err)
    };
    Parsed {
        value,
        end: p.end,
        err,
    }
}

/// The CRTs' wrapping digit loops without errno: msvcrt.dll's own `atoi` / `atol`
/// (`_MSVCR_VER` 0, 32-bit `int`) and `_wtoi64` / `_wtoi64_l` (both DLLs, 64-bit). The bits
/// of the result; the export truncates.
///
/// # Safety
/// `s` is a NUL-terminated string.
pub unsafe fn atoi_wrapping<C: NumUnit>(
    s: *const C,
    c_ctype: impl Fn() -> bool,
    bits64: bool,
) -> Option<u64> {
    // SAFETY: the caller's string.
    let mut i = unsafe { skip_space(s, &c_ctype)? };
    // SAFETY: indexes up to the terminator.
    let at = |i: usize| unsafe { *s.add(i) }.plain();
    let mut minus = false;
    if at(i) == u32::from(b'+') {
        i += 1;
    } else if at(i) == u32::from(b'-') {
        minus = true;
        i += 1;
    }
    let mut ret: u64 = 0;
    while is_digit(at(i)) {
        ret = ret.wrapping_mul(10).wrapping_add(u64::from(at(i) - 0x30));
        i += 1;
    }
    if minus {
        ret = ret.wrapping_neg();
    }
    Some(if bits64 { ret } else { u64::from(ret as u32) })
}

#[cfg(test)]
mod tests;
