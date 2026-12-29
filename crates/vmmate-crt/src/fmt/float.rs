// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//
// The conversions below follow Wine's dlls/msvcrt/printf.h (`pf_output_fp`,
// `pf_output_special_fp`, `pf_output_hex_fp`) and dlls/msvcrt/bnum.h (Copyright 2011, 2020 Piotr
// Caban for CodeWeavers), under the GNU Lesser General Public License version 2.1 or later. This
// library is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without
// even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU
// Lesser General Public License (crates/vmmate-crt/LICENSE) for more details.

//! printf's floating-point conversions (`e E f F g G a A`): exact decimal expansion
//! of the binary value (a base-10^9 fixed-point big number, no approximation: every digit the
//! precision asks for is the true digit), then the CRT's rounding (round-half-up by default,
//! round-half-even with the UCRT's `_CRT_INTERNAL_PRINTF_STANDARD_ROUNDING`), two- or
//! three-digit exponents, `%g`'s trimming, and the special values (the UCRT's `inf`/`nan`/
//! `nan(ind)`, msvcrt.dll's `1.#INF`/`1.#QNAN`/`1.#IND` with their famous precision rounding,
//! `1.#J` for `%.2f` of infinity).

use super::{Flags, Out, R, Unit, fill, format_str, is_one_of};

const LIMB_DIGITS: i32 = 9;
const LIMB_MAX: u32 = 1_000_000_000;
const P10: [u32; 10] = [
    1,
    10,
    100,
    1000,
    10000,
    100_000,
    1_000_000,
    10_000_000,
    100_000_000,
    1_000_000_000,
];
/// limbs (a power of two): Wine's `BNUM_PREC64`, enough for a double's exact expansion
const SIZE: i32 = 128;
const MANT_BITS: i32 = 53;

/// What a float conversion needs from the CRT's state besides the format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FloatInfo {
    /// the locale's decimal point (`localeconv()->decimal_point[0]`, ASCII)
    pub decimal_point: u8,
    /// msvcrt.dll: `_get_output_format() != _TWO_DIGIT_EXPONENT` (ucrtbase reads its option bit)
    pub three_digit_exp: bool,
}

/// The per-call float switches (from the options and [`FloatInfo`]).
#[derive(Clone, Copy)]
pub(super) struct FloatCtx {
    pub dp: u8,
    pub three_digit_exp: bool,
    pub standard_rounding: bool,
    pub legacy_compat: bool,
    /// msvcrt.dll: at most this many significant digits, then zeros (0: exact, the UCRT)
    pub sig_cap: i32,
}

/// Wine's `struct bnum`: a base-10^9 fixed-point number in a circular buffer of limbs; limbs
/// `[b, e)` hold it, least significant first.
struct Bnum {
    b: i32,
    e: i32,
    data: [u32; SIZE as usize],
}

impl Bnum {
    #[inline]
    fn at(&self, i: i32) -> u32 {
        self.data[(i & (SIZE - 1)) as usize]
    }
    #[inline]
    fn set(&mut self, i: i32, v: u32) {
        self.data[(i & (SIZE - 1)) as usize] = v;
    }
    #[inline]
    fn same(i: i32, j: i32) -> bool {
        (i & (SIZE - 1)) == (j & (SIZE - 1))
    }

    /// `bnum_lshift` (shift <= 29): true when a most significant limb was added.
    fn lshift(&mut self, shift: u32) -> bool {
        let mut rest = 0u64;
        let mut i = self.b;
        while i < self.e {
            let tmp = (u64::from(self.at(i)) << shift) + rest;
            rest = tmp / u64::from(LIMB_MAX);
            self.set(i, (tmp % u64::from(LIMB_MAX)) as u32);
            if i == self.b && self.at(i) == 0 {
                self.b += 1;
            }
            i += 1;
        }
        if rest != 0 {
            self.set(self.e, rest as u32);
            self.e += 1;
            if Self::same(self.b, self.e) {
                if self.at(self.b) != 0 {
                    let v = self.at(self.b + 1) | 1;
                    self.set(self.b + 1, v);
                }
                self.b += 1;
            }
            return true;
        }
        false
    }

    /// `bnum_rshift` (shift <= 9): true when the most significant limb was removed.
    fn rshift(&mut self, shift: u32) -> bool {
        let mut rest = 0u32;
        let mut ret = false;
        let mut i = self.e - 1;
        while i >= self.b {
            let tmp = self.at(i) & ((1 << shift) - 1);
            let v = (self.at(i) >> shift) + rest;
            self.set(i, v);
            rest = (LIMB_MAX >> shift) * tmp;
            if i == self.e - 1 && self.at(i) == 0 {
                self.e -= 1;
                ret = true;
            }
            i -= 1;
        }
        if rest != 0 {
            if Self::same(self.b - 1, self.e) {
                let v = self.at(self.b) | 1;
                self.set(self.b, v);
            } else {
                self.b -= 1;
                self.set(self.b, rest);
            }
        }
        ret
    }
}

/// `log10i`: the number of decimal digits of `x` minus one (`x` > 0).
fn log10i(x: u32) -> i32 {
    let mut n = 0;
    while n < 9 && x >= P10[n as usize + 1] {
        n += 1;
    }
    n
}

/// A finite positive double as `m * 2^e2` with `m` in `[2^52, 2^53)` (frexp's mantissa as an
/// integer: Wine's `m` and `e2 - MANT_BITS`).
fn decompose(v: f64) -> (u64, i32) {
    let bits = v.to_bits();
    let exp = ((bits >> 52) & 0x7ff) as i32;
    let frac = bits & ((1u64 << 52) - 1);
    if exp == 0 {
        // subnormal: normalise as frexp does
        let s = frac.leading_zeros() as i32 - 11;
        (frac << s, -1074 - s)
    } else {
        (frac | (1u64 << 52), exp - 1075)
    }
}

/// Puts `x`'s decimal digits, at least `min` of them (zero-padded): `pf_integer_conv` with
/// format `d` then `pf_puts` of its text. Returns the units put.
unsafe fn put_digits<C: Unit>(out: &mut Out<C>, x: u32, min: i32) -> R {
    let mut buf = [C::of(b'0'); 12];
    let mut i = 12usize;
    let mut v = x;
    while v != 0 {
        i -= 1;
        buf[i] = C::of(b'0' + (v % 10) as u8);
        v /= 10;
    }
    let n = (12 - i).max(min.clamp(0, 12) as usize);
    // SAFETY: a local text of n units.
    if unsafe { out.put(buf.as_ptr().add(12 - n), n) } {
        Ok(n as i32)
    } else {
        Err(())
    }
}

#[inline]
unsafe fn put1<C: Unit>(out: &mut Out<C>, b: u8) -> R {
    let c = C::of(b);
    // SAFETY: one local unit.
    if unsafe { out.put(&c, 1) } {
        Ok(1)
    } else {
        Err(())
    }
}

/// `pf_output_fp`'s rounding at `round_pos` significant digits (counted from the first digit
/// of the top limb): the digits below are cut (limbs dropped, the round limb's tail zeroed),
/// the carry may add a digit. Returns the round limb.
fn round_at(
    b: &mut Bnum,
    mut round_pos: i32,
    standard: bool,
    first_limb_len: &mut i32,
    radix_pos: &mut i32,
) -> i32 {
    let mut round_limb = if round_pos <= *first_limb_len {
        b.e + (*first_limb_len - round_pos) / LIMB_DIGITS - 1
    } else {
        b.e - (round_pos - *first_limb_len - 1) / LIMB_DIGITS - 2
    };

    let mut round_up = false;
    if b.b <= round_limb && round_limb < b.e {
        if round_pos <= *first_limb_len {
            round_pos = *first_limb_len - round_pos;
        } else {
            round_pos = LIMB_DIGITS - (round_pos - *first_limb_len) % LIMB_DIGITS;
            if round_pos == LIMB_DIGITS {
                round_pos = 0;
            }
        }
        if round_pos != 0 {
            let p = P10[round_pos as usize];
            let l = b.at(round_limb) % p;
            let v = b.at(round_limb) - l;
            b.set(round_limb, v);
            if !standard {
                round_up = 2 * l >= p;
            } else if 2 * l > p {
                round_up = true;
            } else if 2 * l == p {
                let mut r = round_limb - 1;
                while r >= b.b {
                    if b.at(r) != 0 {
                        round_up = true;
                        break;
                    }
                    r -= 1;
                }
                if !round_up {
                    round_up = (b.at(round_limb) / p) & 1 != 0;
                }
            }
        } else if round_limb > b.b {
            let lo = 2 * u64::from(b.at(round_limb - 1));
            let max = u64::from(LIMB_MAX);
            if !standard {
                round_up = lo >= max;
            } else if lo > max {
                round_up = true;
            } else if lo == max {
                let mut r = round_limb - 2;
                while r >= b.b {
                    if b.at(r) != 0 {
                        round_up = true;
                        break;
                    }
                    r -= 1;
                }
                if !round_up {
                    round_up = b.at(round_limb) & 1 != 0;
                }
            }
        }
        b.b = round_limb;

        if round_up {
            let v = b.at(b.b) + P10[round_pos as usize];
            b.set(b.b, v);
            let mut i = b.b;
            while i < b.e {
                if b.at(i) < LIMB_MAX {
                    break;
                }
                let v = b.at(i) - LIMB_MAX;
                b.set(i, v);
                if i + 1 < b.e {
                    let v = b.at(i + 1) + 1;
                    b.set(i + 1, v);
                } else {
                    b.set(i + 1, 1);
                }
                i += 1;
            }
            if i == b.e - 1 {
                let n = if b.at(b.e - 1) == 0 {
                    1
                } else {
                    log10i(b.at(b.e - 1)) + 1
                };
                if n != *first_limb_len {
                    *first_limb_len = n;
                    *radix_pos += 1;
                    round_pos += 1;
                    if round_pos == LIMB_DIGITS {
                        round_limb += 1;
                    }
                }
            } else if i == b.e {
                *first_limb_len = 1;
                *radix_pos += 1;
                b.e += 1;
                round_pos += 1;
                if round_pos == LIMB_DIGITS {
                    round_limb += 1;
                }
            }
        }
    } else if b.e <= round_limb {
        // 0 or 1 after rounding
        if b.e == round_limb {
            let top = b.at(b.e - 1);
            if !standard {
                round_up = top >= LIMB_MAX / 2;
            } else if top > LIMB_MAX / 2 {
                round_up = true;
            } else if top == LIMB_MAX / 2 {
                let mut r = b.e - 2;
                while r >= b.b {
                    if b.at(r) != 0 {
                        round_up = true;
                        break;
                    }
                    r -= 1;
                }
            }
        }
        b.set(round_limb, u32::from(round_up));
        b.b = round_limb;
        b.e = b.b + 1;
        *first_limb_len = 1;
        *radix_pos += 1;
    }
    round_limb
}

/// `pf_output_fp`: `e E f F g G` of a finite, non-negative `v` (the sign is in `f.sign`).
pub(super) unsafe fn format_fp<C: Unit>(
    out: &mut Out<C>,
    v: f64,
    f: &mut Flags,
    fx: FloatCtx,
) -> R {
    if f.prec == -1 {
        f.prec = 6;
    }
    let mut b = Bnum {
        b: 0,
        e: 0,
        data: [0; SIZE as usize],
    };
    let mut e10: i32 = 0;
    if v != 0.0 {
        let (m, mut e2) = decompose(v);
        b.b = 0;
        b.e = 2;
        b.data[0] = (m % u64::from(LIMB_MAX)) as u32;
        b.data[1] = (m / u64::from(LIMB_MAX)) as u32;
        while e2 > 0 {
            let shift = e2.min(29);
            if b.lshift(shift as u32) {
                e10 += LIMB_DIGITS;
            }
            e2 -= shift;
        }
        while e2 < 0 {
            let shift = (-e2).min(9);
            if b.rshift(shift as u32) {
                e10 -= LIMB_DIGITS;
            }
            e2 += shift;
        }
    } else {
        b.b = 0;
        b.e = 1;
        b.data[0] = 0;
        e10 = -LIMB_DIGITS;
    }

    let mut first_limb_len = if b.at(b.e - 1) == 0 {
        1
    } else {
        log10i(b.at(b.e - 1)) + 1
    };
    let mut radix_pos = first_limb_len + LIMB_DIGITS + e10;
    let fmt = f.format as u8;
    let is_f = |c: u8| c == b'f' || c == b'F';

    let mut round_pos = f.prec;
    if is_f(fmt) {
        round_pos = round_pos.wrapping_add(radix_pos);
    } else if f.prec == 0 || fmt == b'e' || fmt == b'E' {
        round_pos = round_pos.wrapping_add(1);
    }
    // msvcrt.dll (the pre-2015 CRT) converts 17 significant digits and pads with zeros:
    // printf("%.30f", 1.0 / 3) is "0.333333333333333310000000000000" on Windows (Wine's
    // msvcrt test_sprintf, a todo there: Wine prints the exact digits). A first rounding at
    // the cap; the one at the requested position then finds only zeros below it.
    if fx.sig_cap > 0 && round_pos > fx.sig_cap {
        round_at(
            &mut b,
            fx.sig_cap,
            fx.standard_rounding,
            &mut first_limb_len,
            &mut radix_pos,
        );
    }
    let round_limb = round_at(
        &mut b,
        round_pos,
        fx.standard_rounding,
        &mut first_limb_len,
        &mut radix_pos,
    );

    let mut trim_tail = false;
    if fmt == b'g' || fmt == b'G' {
        trim_tail = true;
        if radix_pos >= -3 && radix_pos <= f.prec {
            f.format -= 1;
            if f.prec == 0 {
                f.prec += 1;
            }
            f.prec = f.prec.wrapping_sub(radix_pos);
        } else {
            f.format -= 2;
            if f.prec > 0 {
                f.prec -= 1;
            }
        }
    }
    let fmt = f.format as u8;

    if trim_tail && !f.alternate {
        let mut i = round_limb;
        while f.prec > 0 && i < b.e {
            // the zero limbs below the number in one step: Wine's loop takes them one at a time,
            // seconds for a precision near INT_MAX (same answer)
            if i < b.b && i != round_limb {
                let rest = i64::from(f.prec) - i64::from(b.b - i) * i64::from(LIMB_DIGITS);
                if rest <= 0 {
                    f.prec = 0;
                    break;
                }
                f.prec = rest as i32;
                i = b.b;
                continue;
            }
            let mut l = if i >= b.b { b.at(i) } else { 0 };
            let limb_len = if i == round_limb {
                let mut r = if is_f(fmt) {
                    radix_pos.wrapping_add(f.prec)
                } else {
                    f.prec.wrapping_add(1)
                };
                r = (first_limb_len + LIMB_DIGITS * (b.e - 1 - b.b)).wrapping_sub(r);
                r %= LIMB_DIGITS;
                if r < 0 {
                    r += LIMB_DIGITS;
                }
                l /= P10[r as usize];
                LIMB_DIGITS - r
            } else {
                LIMB_DIGITS
            };
            if l == 0 {
                f.prec -= limb_len;
            } else {
                while l % 10 == 0 {
                    f.prec -= 1;
                    l /= 10;
                }
            }
            if f.prec <= 0 {
                f.prec = 0;
                break;
            }
            if l != 0 {
                break;
            }
            i += 1;
        }
    }

    let mut len = f.prec;
    if f.prec != 0 || f.alternate {
        len = len.wrapping_add(1);
    }
    if is_f(fmt) {
        len = len.wrapping_add(if radix_pos > 0 { radix_pos } else { 1 });
    } else if fmt == b'e' || fmt == b'E' {
        radix_pos -= 1;
        if !trim_tail || radix_pos != 0 {
            len = len.wrapping_add(3);
            if fx.three_digit_exp || !(-99..=99).contains(&radix_pos) {
                len = len.wrapping_add(3);
            } else {
                len = len.wrapping_add(2);
            }
        } else {
            len = len.wrapping_add(1);
        }
    }

    // SAFETY: Out checks the room; every text is local.
    unsafe {
        let mut ret = fill(out, len, f, true)?;
        if is_f(fmt) {
            if radix_pos <= 0 {
                ret = ret.wrapping_add(put1(out, b'0')?);
            }
            let mut limb_len = LIMB_DIGITS;
            let mut i = b.e - 1;
            while radix_pos > 0 && i >= b.b {
                limb_len = if i == b.e - 1 {
                    first_limb_len
                } else {
                    LIMB_DIGITS
                };
                let mut l = b.at(i);
                let n;
                if limb_len > radix_pos {
                    n = radix_pos;
                    l /= P10[(limb_len - radix_pos) as usize];
                    limb_len -= radix_pos;
                } else {
                    n = limb_len;
                    limb_len = LIMB_DIGITS;
                }
                radix_pos -= n;
                ret = ret.wrapping_add(put_digits(out, l, n)?);
                i -= 1;
            }
            if radix_pos > 0 {
                if !out.pad(C::of(b'0'), radix_pos as usize) {
                    return Err(());
                }
                ret = ret.wrapping_add(radix_pos);
                radix_pos = 0;
            }
            if f.prec != 0 || f.alternate {
                ret = ret.wrapping_add(put1(out, fx.dp)?);
            }
            let mut prec = f.prec;
            while prec > 0 && radix_pos + LIMB_DIGITS - first_limb_len < 0 {
                ret = ret.wrapping_add(put1(out, b'0')?);
                radix_pos += 1;
                prec -= 1;
            }
            while prec > 0 && i >= b.b {
                let mut l = b.at(i);
                if limb_len != LIMB_DIGITS {
                    l %= P10[limb_len as usize];
                }
                let n;
                if limb_len > prec {
                    n = prec;
                    l /= P10[(limb_len - prec) as usize];
                } else {
                    n = limb_len;
                    limb_len = LIMB_DIGITS;
                }
                prec -= n;
                ret = ret.wrapping_add(put_digits(out, l, n)?);
                i -= 1;
            }
            if prec > 0 {
                if !out.pad(C::of(b'0'), prec as usize) {
                    return Err(());
                }
                ret = ret.wrapping_add(prec);
            }
        } else {
            let l = b.at(b.e - 1) / P10[(first_limb_len - 1) as usize];
            ret = ret.wrapping_add(put1(out, b'0' + l as u8)?);
            if f.prec != 0 || f.alternate {
                ret = ret.wrapping_add(put1(out, fx.dp)?);
            }
            let mut prec = f.prec;
            let mut limb_len = LIMB_DIGITS;
            let mut i = b.e - 1;
            while prec > 0 && i >= b.b {
                let mut l = b.at(i);
                if i == b.e - 1 {
                    limb_len = first_limb_len - 1;
                    l %= P10[limb_len as usize];
                }
                let n;
                if limb_len > prec {
                    n = prec;
                    l /= P10[(limb_len - prec) as usize];
                } else {
                    n = limb_len;
                    limb_len = LIMB_DIGITS;
                }
                prec -= n;
                ret = ret.wrapping_add(put_digits(out, l, n)?);
                i -= 1;
            }
            if prec > 0 {
                if !out.pad(C::of(b'0'), prec as usize) {
                    return Err(());
                }
                ret = ret.wrapping_add(prec);
            }
            if !trim_tail || radix_pos != 0 {
                ret = ret.wrapping_add(put1(out, fmt)?);
                ret = ret.wrapping_add(put1(out, if radix_pos < 0 { b'-' } else { b'+' })?);
                ret = ret.wrapping_add(put_digits(
                    out,
                    radix_pos.unsigned_abs(),
                    if fx.three_digit_exp { 3 } else { 2 },
                )?);
            }
        }
        let r = fill(out, len, f, false)?;
        Ok(ret.wrapping_add(r))
    }
}

/// A short local text as units with a NUL (for `format_str`'s measuring path).
fn text<C: Unit, const N: usize>(s: &[u8]) -> [C; N] {
    let mut t = [C::of(0); N];
    for (k, &b) in s.iter().enumerate().take(N - 1) {
        t[k] = C::of(b);
    }
    t
}

/// `pf_output_special_fp`: infinity and NaN (`v` non-negative; a set sign bit is `f.sign` '-').
pub(super) unsafe fn format_special<C: Unit>(
    out: &mut Out<C>,
    v: f64,
    f: &mut Flags,
    fx: FloatCtx,
) -> R {
    let fmt = f.format as u8;
    if !fx.legacy_compat {
        let upper = is_one_of(f.format, b"AEFG");
        let s: &[u8] = if v.is_infinite() {
            if upper { b"INF" } else { b"inf" }
        } else if f.sign == u32::from(b'-') {
            if upper { b"NAN(IND)" } else { b"nan(ind)" }
        } else if upper {
            b"NAN"
        } else {
            b"nan"
        };
        f.prec = -1;
        f.pad_zero = false;
        let t: [C; 12] = text(s);
        // SAFETY: a local NUL-terminated text.
        return unsafe { format_str(out, t.as_ptr(), -1, f) };
    }

    // msvcrt.dll's "workaround a bug in native implementation" (Wine)
    if fmt == b'g' || fmt == b'G' {
        f.prec = f.prec.wrapping_sub(1);
    }
    let is_a = fmt == b'a' || fmt == b'A';
    let mut len = 0i32;
    let mut pfx = [0u8; 16];
    let mut p = 0usize;
    if f.pad_zero && is_a {
        if f.sign != 0 {
            pfx[p] = f.sign as u8;
            p += 1;
        }
        pfx[p] = b'0';
        pfx[p + 1] = if fmt == b'a' { b'x' } else { b'X' };
        p += 2;
        let t: [C; 16] = text(&pfx[..p]);
        // SAFETY: a local text of p units.
        if !unsafe { out.put(t.as_ptr(), p) } {
            return Err(());
        }
        len += p as i32;
        f.width = f.width.wrapping_sub(p as i32);
    }
    p = 0;
    if !f.pad_zero && is_a {
        pfx[0] = b'0';
        pfx[1] = if fmt == b'a' { b'x' } else { b'X' };
        p = 2;
    }
    pfx[p] = b'1';
    pfx[p + 1] = fx.dp;
    pfx[p + 2] = b'#';
    p += 3;
    let mut frac_len: i32 = 1;
    let tail: &[u8] = if v.is_infinite() {
        b"INF"
    } else if f.sign == u32::from(b'-') {
        b"IND"
    } else {
        b"QNAN"
    };
    pfx[p..p + tail.len()].copy_from_slice(tail);
    p += tail.len();
    frac_len += tail.len() as i32;
    let pfx_len = p as i32;
    if len != 0 {
        f.sign = 0;
    }
    if f.prec >= 0 && f.prec < frac_len {
        let k = (pfx_len + f.prec - frac_len - 1) as usize;
        pfx[k] = pfx[k].wrapping_add(1);
    }

    let mut sfx = [0u8; 8];
    let mut s = 0usize;
    if is_one_of(f.format, b"aAeE") {
        sfx[s] = match fmt {
            b'a' => b'p',
            b'A' => b'P',
            b'e' => b'e',
            _ => b'E',
        };
        sfx[s + 1] = b'+';
        sfx[s + 2] = b'0';
        s += 3;
        if fmt == b'e' || fmt == b'E' {
            sfx[s] = b'0';
            s += 1;
            if fx.three_digit_exp {
                sfx[s] = b'0';
                s += 1;
            }
        }
    }
    let mut sfx_len = if !f.alternate && (fmt == b'g' || fmt == b'G') {
        frac_len
    } else {
        f.prec
    };
    if sfx_len == -1 {
        if is_one_of(f.format, b"fFeE") {
            sfx_len = 6;
        } else if is_a {
            sfx_len = 13;
        }
    }
    sfx_len = sfx_len.wrapping_add(s as i32 - frac_len);
    if sfx_len > 0 {
        f.width = f.width.wrapping_sub(sfx_len);
    }
    if f.prec >= 0 {
        if f.prec == 0 {
            f.prec -= 1;
        }
        f.prec = f.prec.wrapping_add(pfx_len - frac_len);
    }
    let t: [C; 16] = text(&pfx[..p]);
    // SAFETY: local NUL-terminated texts.
    unsafe {
        len = len.wrapping_add(format_str(out, t.as_ptr(), -1, f)?);
        f.width = sfx_len;
        f.pad_zero = true;
        f.prec = -1;
        f.sign = 0;
        let t: [C; 8] = text(&sfx[..s]);
        len = len.wrapping_add(format_str(out, t.as_ptr(), -1, f)?);
    }
    Ok(len)
}

/// `pf_output_hex_fp`: `a A` of a finite, non-negative `v`.
pub(super) unsafe fn format_hex<C: Unit>(
    out: &mut Out<C>,
    v: f64,
    f: &mut Flags,
    fx: FloatCtx,
) -> R {
    let fmt = f.format as u8;
    let digits: &[u8; 16] = if fmt == b'A' {
        b"0123456789ABCDEF"
    } else {
        b"0123456789abcdef"
    };
    let mut mant = v.to_bits() << 1;
    let mut exp = (mant >> MANT_BITS) as i32 - 1023;
    mant = (mant << 11) >> 12;
    let mut len = 0i32;
    let mut sfx_len = 0i32;
    // "0x" + leading digit + point + 13 digits
    let mut pfx = [0u8; 4 + 13 + 1];
    let mut p = 0usize;
    if f.pad_zero {
        let mut k = 0;
        if f.sign != 0 {
            pfx[k] = f.sign as u8;
            k += 1;
        }
        pfx[k] = b'0';
        pfx[k + 1] = if fmt == b'a' { b'x' } else { b'X' };
        k += 2;
        let t: [C; 8] = text(&pfx[..k]);
        // SAFETY: a local text of k units.
        if !unsafe { out.put(t.as_ptr(), k) } {
            return Err(());
        }
        len += k as i32;
        f.width = f.width.wrapping_sub(k as i32);
        f.sign = 0;
    } else {
        pfx[0] = b'0';
        pfx[1] = if fmt == b'a' { b'x' } else { b'X' };
        p = 2;
    }
    if exp == -1023 {
        if mant == 0 {
            exp = 0;
        } else {
            exp += 1;
        }
        pfx[p] = b'0';
    } else {
        pfx[p] = b'1';
    }
    let lead = p;
    pfx[p + 1] = fx.dp;
    p += 2;
    for r in (0..13).rev() {
        pfx[p + r] = digits[(mant & 15) as usize];
        mant >>= 4;
    }
    let prec = f.prec;
    if prec == 0 {
        if pfx[p] >= b'8' {
            pfx[lead] += 1;
        }
        if !f.alternate {
            p -= 1;
        }
    } else if prec > 0 && prec < 13 {
        let pr = prec as usize;
        let mut round_up = false;
        if !fx.standard_rounding {
            round_up = pfx[p + pr] >= b'8';
        } else if pfx[p + pr] > b'8' {
            round_up = true;
        } else if pfx[p + pr] == b'8' {
            round_up = pfx[p + pr + 1..p + 13].iter().any(|&c| c != b'0');
            if !round_up {
                let c = pfx[p + pr - 1];
                round_up = if c <= b'9' {
                    (c - b'0') & 1 != 0
                } else if c <= b'F' {
                    (c - b'A') & 1 != 0
                } else {
                    (c - b'a') & 1 != 0
                };
            }
        }
        let mut r = pr as isize - 1;
        while r >= 0 && round_up {
            let c = &mut pfx[p + r as usize];
            round_up = false;
            if *c == b'f' || *c == b'F' {
                *c = b'0';
                round_up = true;
            } else if *c == b'9' {
                *c = if fmt == b'a' { b'a' } else { b'A' };
            } else {
                *c += 1;
            }
            r -= 1;
        }
        if round_up {
            pfx[lead] += 1;
        }
        p += pr;
    } else {
        p += 13;
        if prec > 13 {
            sfx_len += prec - 13;
        }
    }

    let mut sfx = [0u8; 8];
    sfx[0] = if fmt == b'a' { b'p' } else { b'P' };
    sfx[1] = if exp < 0 { b'-' } else { b'+' };
    let mut e = exp.unsigned_abs();
    let mut d = [0u8; 4];
    let mut nd = 0;
    loop {
        d[nd] = b'0' + (e % 10) as u8;
        nd += 1;
        e /= 10;
        if e == 0 || nd == 4 {
            break;
        }
    }
    for k in 0..nd {
        sfx[2 + k] = d[nd - 1 - k];
    }
    let s = 2 + nd;
    sfx_len += s as i32;

    f.width = f.width.wrapping_sub(sfx_len);
    f.prec = -1;
    let t: [C; 19] = text(&pfx[..p]);
    // SAFETY: local NUL-terminated texts.
    unsafe {
        len = len.wrapping_add(format_str(out, t.as_ptr(), -1, f)?);
        f.width = sfx_len;
        f.pad_zero = true;
        f.sign = 0;
        let t: [C; 8] = text(&sfx[..s]);
        len = len.wrapping_add(format_str(out, t.as_ptr(), -1, f)?);
    }
    Ok(len)
}
