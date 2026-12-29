//! Exact x87 extended-precision arithmetic in software.
//!
//! The interpreter's x87 arithmetic (FADD/FSUB/FMUL/FDIV/FSQRT in every form), compares,
//! integer conversions, FRNDINT and the narrowing stores of values the double registers cannot
//! hold go through here: the exact result, rounded once to the precision control's width
//! (24, 53 or 64 bits) by the rounding control, in the 15-bit exponent range, with x87's
//! masked responses (denormal results, the overflow value per rounding mode) and flags (PE, UE
//! after rounding, OE, C1 = rounded up in magnitude).
//!
//! Values are unpacked into [`Val`]; [`round`] rounds an exact intermediate (a 128-bit
//! significand plus a sticky bit) to any binary format ([`Fmt`]): the extended register at a
//! precision, double or single.
//!
//! Written from the Intel SDM vol. 1 ch. 4 and 8 and IEEE 754.

/// An x87 value, unpacked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Val {
    /// Signed zero.
    Zero(bool),
    /// `(-1)^neg * m * 2^(e - 63)`: `m`'s bit 63 is set and `e` is unbounded (denormals are
    /// normalized).
    Fin { neg: bool, e: i32, m: u64 },
    /// Signed infinity.
    Inf(bool),
    /// A NaN with its 64-bit significand (bit 63 set; bit 62 is the quiet bit).
    Nan { neg: bool, m: u64 },
    /// Encodings the 387 and later reject (pseudo-NaN, pseudo-infinity, unnormal): invalid
    /// operands.
    Bad,
}

/// The quiet bit of a NaN's significand.
pub const QBIT: u64 = 1 << 62;

/// The real indefinite.
pub const INDEF: Val = Val::Nan {
    neg: true,
    m: 0xc000_0000_0000_0000,
};

impl Val {
    pub fn is_nan(self) -> bool {
        matches!(self, Val::Nan { .. } | Val::Bad)
    }

    /// A signalling NaN (or an unsupported encoding, which is invalid the same way).
    pub fn is_snan(self) -> bool {
        match self {
            Val::Nan { m, .. } => m & QBIT == 0,
            Val::Bad => true,
            _ => false,
        }
    }

    pub fn sign(self) -> bool {
        match self {
            Val::Zero(n) | Val::Inf(n) => n,
            Val::Fin { neg, .. } | Val::Nan { neg, .. } => neg,
            Val::Bad => false,
        }
    }

    /// The value with its sign flipped (NaNs too; nothing is quieted).
    pub fn negate(self) -> Val {
        match self {
            Val::Zero(n) => Val::Zero(!n),
            Val::Inf(n) => Val::Inf(!n),
            Val::Fin { neg, e, m } => Val::Fin { neg: !neg, e, m },
            Val::Nan { neg, m } => Val::Nan { neg: !neg, m },
            Val::Bad => Val::Bad,
        }
    }
}

/// An 80-bit value unpacked; the flag is true for a denormal or pseudo-denormal encoding
/// (exponent field zero, significand nonzero), which raises DE as an arithmetic operand.
pub fn from_raw(b: &[u8; 10]) -> (Val, bool) {
    let m = u64::from_le_bytes(b[..8].try_into().unwrap());
    let se = u16::from_le_bytes([b[8], b[9]]);
    let neg = se & 0x8000 != 0;
    let ex = (se & 0x7fff) as i32;
    if ex == 0x7fff {
        return if m >> 63 == 0 {
            (Val::Bad, false)
        } else if m << 1 == 0 {
            (Val::Inf(neg), false)
        } else {
            (Val::Nan { neg, m }, false)
        };
    }
    if m == 0 {
        return if ex == 0 {
            (Val::Zero(neg), false)
        } else {
            (Val::Bad, false)
        };
    }
    if ex == 0 {
        // value = m * 2^(1 - 16383 - 63)
        let lz = m.leading_zeros() as i32;
        return (
            Val::Fin {
                neg,
                e: -16382 - lz,
                m: m << lz,
            },
            true,
        );
    }
    if m >> 63 == 0 {
        return (Val::Bad, false);
    }
    (
        Val::Fin {
            neg,
            e: ex - 16383,
            m,
        },
        false,
    )
}

/// The 80-bit encoding of `v`. A finite value must be representable (as [`round`] leaves it
/// for the extended format): in the normal range, or a denormal whose low bits are zero.
pub fn to_raw(v: Val) -> [u8; 10] {
    let (neg, se, m): (bool, u16, u64) = match v {
        Val::Zero(n) => (n, 0, 0),
        Val::Inf(n) => (n, 0x7fff, 1 << 63),
        Val::Nan { neg, m } => (neg, 0x7fff, m),
        Val::Bad => return to_raw(INDEF),
        Val::Fin { neg, e, m } => {
            let ex = e + 16383;
            if ex >= 0x7fff {
                (neg, 0x7fff, 1 << 63)
            } else if ex >= 1 {
                (neg, ex as u16, m)
            } else {
                let sh = (1 - ex) as u32;
                (neg, 0, if sh >= 64 { 0 } else { m >> sh })
            }
        }
    };
    let mut out = [0u8; 10];
    out[..8].copy_from_slice(&m.to_le_bytes());
    out[8..].copy_from_slice(&(se | (neg as u16) << 15).to_le_bytes());
    out
}

/// A double, exactly (signalling NaNs stay signalling).
pub fn from_f64(x: f64) -> Val {
    let b = x.to_bits();
    let neg = b >> 63 != 0;
    let ex = ((b >> 52) & 0x7ff) as i32;
    let f = b & ((1 << 52) - 1);
    if ex == 0x7ff {
        return if f == 0 {
            Val::Inf(neg)
        } else {
            Val::Nan {
                neg,
                m: 1 << 63 | f << 11,
            }
        };
    }
    if ex == 0 {
        if f == 0 {
            return Val::Zero(neg);
        }
        let lz = f.leading_zeros() as i32;
        // value = f * 2^-1074; f's top bit is bit 63 - lz
        return Val::Fin {
            neg,
            e: 63 - lz - 1074,
            m: f << lz,
        };
    }
    Val::Fin {
        neg,
        e: ex - 1023,
        m: 1 << 63 | f << 11,
    }
}

/// An m32 float, exactly (signalling NaNs stay signalling).
pub fn from_f32_bits(b: u32) -> Val {
    let neg = b >> 31 != 0;
    let ex = ((b >> 23) & 0xff) as i32;
    let f = (b & 0x7f_ffff) as u64;
    if ex == 0xff {
        return if f == 0 {
            Val::Inf(neg)
        } else {
            Val::Nan {
                neg,
                m: 1 << 63 | f << 40,
            }
        };
    }
    if ex == 0 {
        if f == 0 {
            return Val::Zero(neg);
        }
        let lz = f.leading_zeros() as i32;
        return Val::Fin {
            neg,
            e: 63 - lz - 149,
            m: f << lz,
        };
    }
    Val::Fin {
        neg,
        e: ex - 127,
        m: 1 << 63 | f << 40,
    }
}

/// A 64-bit integer, exactly.
pub fn from_i64(v: i64) -> Val {
    if v == 0 {
        return Val::Zero(false);
    }
    let a = v.unsigned_abs();
    let lz = a.leading_zeros() as i32;
    Val::Fin {
        neg: v < 0,
        e: 63 - lz,
        m: a << lz,
    }
}

// ---------------------------------------------------------------------------------------------
// Rounding

/// A binary floating-point format: `p` significand bits, normal exponents `emin..=emax`
/// (the exponent of the leading bit), `lsb_min` the exponent of the smallest denormal's bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fmt {
    pub p: u32,
    pub emin: i32,
    pub emax: i32,
    pub lsb_min: i32,
}

/// The extended register format rounded to `p` bits (the precision control): the exponent
/// range is always the 15-bit one; the precision control's rounding position is a fixed bit
/// of the significand field, so a denormal result's last bit is 2^(-16382 - (p - 1)).
pub const fn ext(p: u32) -> Fmt {
    Fmt {
        p,
        emin: -16382,
        emax: 16383,
        lsb_min: -16382 - (p as i32 - 1),
    }
}

pub const F64: Fmt = Fmt {
    p: 53,
    emin: -1022,
    emax: 1023,
    lsb_min: -1074,
};

pub const F32: Fmt = Fmt {
    p: 24,
    emin: -126,
    emax: 127,
    lsb_min: -149,
};

/// A rounded result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rnd {
    pub v: Val,
    pub inexact: bool,
    /// The magnitude was rounded up (C1).
    pub up: bool,
    /// Tiny after rounding (below the normal range; UE with `inexact`).
    pub tiny: bool,
    /// Overflow (OE; `v` is the infinity or the largest finite value by the rounding mode).
    pub ovf: bool,
}

/// `sig >> drop` rounded by `rc` (0 nearest-even, 1 down, 2 up, 3 toward zero) for a value
/// of sign `neg`, `sticky` meaning nonzero bits below `sig`. `drop` may be 0..=any; at 128
/// and beyond the kept part is zero. Returns (kept, inexact, rounded up in magnitude).
fn rbits(neg: bool, sig: u128, sticky: bool, drop: i64, rc: u16) -> (u128, bool, bool) {
    if drop <= 0 {
        // nothing dropped (callers never shift left)
        let up = sticky
            && match rc & 3 {
                1 => neg,
                2 => !neg,
                _ => false,
            };
        return (sig + up as u128, sticky, up);
    }
    let (k, half, rest) = if drop > 128 {
        (0, false, sig != 0 || sticky)
    } else if drop == 128 {
        (0, sig >> 127 != 0, sig << 1 != 0 || sticky)
    } else {
        let d = drop as u32;
        (
            sig >> d,
            (sig >> (d - 1)) & 1 != 0,
            sig & ((1u128 << (d - 1)) - 1) != 0 || sticky,
        )
    };
    let inexact = half || rest;
    let up = match rc & 3 {
        0 => half && (rest || k & 1 != 0),
        1 => inexact && neg,
        2 => inexact && !neg,
        _ => false,
    };
    (k + up as u128, inexact, up)
}

/// Round the exact value `(-1)^neg * sig * 2^(e - 127)` (plus a nonzero amount below
/// `sig`'s last bit when `sticky`; `sig` nonzero, not necessarily normalized) to format `f`
/// by rounding control `rc`. Tininess is detected after rounding (with an unbounded
/// exponent, as x86 does); a tiny result is then rounded again at the denormal position
/// (x87's and SSE's masked underflow response).
pub fn round(neg: bool, e: i32, sig: u128, sticky: bool, f: Fmt, rc: u16) -> Rnd {
    debug_assert!(sig != 0);
    let lz = sig.leading_zeros();
    let sig = sig << lz;
    let e = e - lz as i32;
    let p = f.p as i64;
    let (k, inexact, up) = rbits(neg, sig, sticky, 128 - p, rc);
    let carry = k >> p != 0;
    let eu = if carry { e + 1 } else { e };
    if eu > f.emax {
        let to_inf = match rc & 3 {
            0 => true,
            1 => neg,
            2 => !neg,
            _ => false,
        };
        let v = if to_inf {
            Val::Inf(neg)
        } else {
            Val::Fin {
                neg,
                e: f.emax,
                m: !0u64 << (64 - f.p),
            }
        };
        return Rnd {
            v,
            inexact: true,
            up: to_inf,
            tiny: false,
            ovf: true,
        };
    }
    if eu >= f.emin {
        let m = if carry {
            1u64 << 63
        } else {
            (k as u64) << (64 - f.p)
        };
        return Rnd {
            v: Val::Fin { neg, e: eu, m },
            inexact,
            up,
            tiny: false,
            ovf: false,
        };
    }
    // tiny: the bits from 2^e down to 2^lsb_min are what the format holds
    let avail = (e - f.lsb_min + 1) as i64;
    let p_eff = avail.min(p);
    let (k, inexact, up) = rbits(neg, sig, sticky, 128 - p_eff, rc);
    if k == 0 {
        return Rnd {
            v: Val::Zero(neg),
            inexact,
            up,
            tiny: true,
            ovf: false,
        };
    }
    // value = k * 2^q
    let q = e as i64 + 1 - p_eff;
    let t = 127 - k.leading_zeros() as i64;
    let m = if t >= 63 {
        (k >> (t - 63)) as u64
    } else {
        (k << (63 - t)) as u64
    };
    Rnd {
        v: Val::Fin {
            neg,
            e: (q + t) as i32,
            m,
        },
        inexact,
        up,
        tiny: true,
        ovf: false,
    }
}

/// [`round`] of a finite value already unpacked (narrowing it to another format).
pub fn round_val(v: Val, f: Fmt, rc: u16) -> Rnd {
    match v {
        Val::Fin { neg, e, m } => round(neg, e, (m as u128) << 64, false, f, rc),
        _ => Rnd {
            v,
            inexact: false,
            up: false,
            tiny: false,
            ovf: false,
        },
    }
}

// ---------------------------------------------------------------------------------------------
// Operations (NaN operands are the caller's: see crate::x87)

/// An operation's exact result before rounding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Res {
    /// Finite nonzero: `(-1)^neg * sig * 2^(e - 127)`, plus a nonzero amount below `sig`'s
    /// last bit when `sticky`; still to be rounded.
    Num {
        neg: bool,
        e: i32,
        sig: u128,
        sticky: bool,
    },
    /// Exact as it is (zeros, infinities): no rounding, no flag.
    Exact(Val),
    /// Invalid operation (IE; the masked result is the indefinite).
    Invalid,
    /// Division of a finite nonzero value by zero (ZE; the masked result is this infinity).
    DivZero(bool),
}

fn num(neg: bool, e: i32, m: u64) -> Res {
    Res::Num {
        neg,
        e,
        sig: (m as u128) << 64,
        sticky: false,
    }
}

/// `a + b`; `rc` decides the sign of an exact zero sum of opposite signs.
pub fn add(a: Val, b: Val, rc: u16) -> Res {
    use Val::*;
    match (a, b) {
        (Bad, _) | (_, Bad) | (Nan { .. }, _) | (_, Nan { .. }) => Res::Invalid,
        (Inf(x), Inf(y)) => {
            if x == y {
                Res::Exact(Inf(x))
            } else {
                Res::Invalid
            }
        }
        (Inf(x), _) | (_, Inf(x)) => Res::Exact(Inf(x)),
        (Zero(x), Zero(y)) => Res::Exact(Zero(if x == y { x } else { rc & 3 == 1 })),
        (Zero(_), Fin { neg, e, m }) | (Fin { neg, e, m }, Zero(_)) => num(neg, e, m),
        (
            Fin {
                neg: na,
                e: ea,
                m: ma,
            },
            Fin {
                neg: nb,
                e: eb,
                m: mb,
            },
        ) => {
            // the larger magnitude first
            let ((nx, ex, mx), (ny, ey, my)) = if (ea, ma) >= (eb, mb) {
                ((na, ea, ma), (nb, eb, mb))
            } else {
                ((nb, eb, mb), (na, ea, ma))
            };
            let d = (ex - ey) as i64;
            // x's leading bit at bit 126 (room for a carry), y shifted by d
            let a = (mx as u128) << 63;
            let yb = (my as u128) << 63;
            let (b, sticky) = if d >= 127 {
                (0, true)
            } else {
                let d = d as u32;
                (yb >> d, d > 0 && yb & ((1u128 << d) - 1) != 0)
            };
            let s = if nx == ny {
                a + b
            } else {
                // the truncated part of y makes the difference smaller: one unit off, the
                // rest stays below the last bit (sticky)
                a - b - sticky as u128
            };
            if s == 0 && !sticky {
                return Res::Exact(Zero(rc & 3 == 1));
            }
            // bit 126 has x's leading weight 2^ex, so bit 127 has 2^(ex + 1)
            Res::Num {
                neg: nx,
                e: ex + 1,
                sig: s,
                sticky,
            }
        }
    }
}

/// `a * b`.
pub fn mul(a: Val, b: Val) -> Res {
    use Val::*;
    let neg = a.sign() != b.sign();
    match (a, b) {
        (Bad, _) | (_, Bad) | (Nan { .. }, _) | (_, Nan { .. }) => Res::Invalid,
        (Inf(_), Zero(_)) | (Zero(_), Inf(_)) => Res::Invalid,
        (Inf(_), _) | (_, Inf(_)) => Res::Exact(Inf(neg)),
        (Zero(_), _) | (_, Zero(_)) => Res::Exact(Zero(neg)),
        (Fin { e: ea, m: ma, .. }, Fin { e: eb, m: mb, .. }) => {
            // bit 126 of the product has weight 2^(ea + eb)
            Res::Num {
                neg,
                e: ea + eb + 1,
                sig: ma as u128 * mb as u128,
                sticky: false,
            }
        }
    }
}

/// `a / b`.
pub fn div(a: Val, b: Val) -> Res {
    use Val::*;
    let neg = a.sign() != b.sign();
    match (a, b) {
        (Bad, _) | (_, Bad) | (Nan { .. }, _) | (_, Nan { .. }) => Res::Invalid,
        (Inf(_), Inf(_)) | (Zero(_), Zero(_)) => Res::Invalid,
        (Inf(_), _) => Res::Exact(Inf(neg)),
        (_, Inf(_)) => Res::Exact(Zero(neg)),
        (Zero(_), _) => Res::Exact(Zero(neg)),
        (_, Zero(_)) => Res::DivZero(neg),
        (Fin { e: ea, m: ma, .. }, Fin { e: eb, m: mb, .. }) => {
            // Q = floor(ma * 2^96 / mb) in two steps (each numerator below 2^128): at least
            // 95 significant bits, the remainder's nonzero part sticky
            let d = mb as u128;
            let n1 = (ma as u128) << 64;
            let (q1, r1) = (n1 / d, n1 % d);
            let n2 = r1 << 32;
            let (q2, r2) = (n2 / d, n2 % d);
            let q = q1 << 32 | q2;
            // bit k of Q has weight 2^(k - 96 + ea - eb)
            Res::Num {
                neg,
                e: ea - eb + 31,
                sig: q,
                sticky: r2 != 0,
            }
        }
    }
}

/// `sqrt(a)`.
pub fn sqrt(a: Val) -> Res {
    use Val::*;
    match a {
        Bad | Nan { .. } => Res::Invalid,
        Zero(n) => Res::Exact(Zero(n)),
        Inf(false) => Res::Exact(Inf(false)),
        Inf(true) => Res::Invalid,
        Fin { neg: true, .. } => Res::Invalid,
        Fin { e, m, .. } => {
            // a = m * 2^x, x = e - 63, made even
            let mut x = e - 63;
            let mut r = m as u128;
            if x & 1 != 0 {
                r <<= 1;
                x -= 1;
            }
            // root = floor(sqrt(r * 4^K)) digit by digit (one root bit per radicand pair):
            // r has at most 65 bits (33 pairs), K = 40 zero pairs give a root of at least 72
            // bits; the remainder stays below 2 * root + 1 < 2^75
            const K: u32 = 40;
            let pairs_r = (128 - r.leading_zeros()).div_ceil(2);
            let (mut rem, mut root) = (0u128, 0u128);
            for i in (0..pairs_r + K).rev() {
                let pair = if i >= K { (r >> (2 * (i - K))) & 3 } else { 0 };
                rem = rem << 2 | pair;
                let t = root << 2 | 1;
                if rem >= t {
                    rem -= t;
                    root = root << 1 | 1;
                } else {
                    root <<= 1;
                }
            }
            // sqrt(a) = sqrt(r * 4^K) * 2^(x / 2 - K): bit k of root has weight
            // 2^(k + x / 2 - K)
            Res::Num {
                neg: false,
                e: 127 + x / 2 - K as i32,
                sig: root,
                sticky: rem != 0,
            }
        }
    }
}

/// Ordering of two non-NaN values: -1, 0, 1 (zeros of either sign are equal).
pub fn cmp(a: Val, b: Val) -> i8 {
    // a key that orders magnitudes: class, exponent, significand
    fn key(v: Val) -> (bool, i32, i64, u64) {
        match v {
            Val::Zero(_) => (false, 0, i64::MIN, 0),
            Val::Fin { neg, e, m } => (neg, 1, e as i64, m),
            Val::Inf(n) => (n, 2, 0, 0),
            _ => (false, 0, i64::MIN, 0),
        }
    }
    let (sa, ca, ea, ma) = key(a);
    let (sb, cb, eb, mb) = key(b);
    let za = matches!(a, Val::Zero(_));
    let zb = matches!(b, Val::Zero(_));
    if za && zb {
        return 0;
    }
    // signed: a zero is neither negative nor positive
    let neg_a = !za && sa;
    let neg_b = !zb && sb;
    if neg_a != neg_b {
        return if neg_a { -1 } else { 1 };
    }
    let mag = (ca, ea, ma).cmp(&(cb, eb, mb)) as i8;
    if neg_a { -mag } else { mag }
}

/// `v` rounded to an integer by `rc` (FRNDINT): (value, inexact, rounded up in magnitude).
pub fn round_int(v: Val, rc: u16) -> (Val, bool, bool) {
    let Val::Fin { neg, e, m } = v else {
        return (v, false, false);
    };
    if e >= 63 {
        return (v, false, false);
    }
    // bit 127 of sig has weight 2^e; the integer part is sig >> (127 - e)
    let (k, inexact, up) = rbits(neg, (m as u128) << 64, false, 127 - e as i64, rc);
    if k == 0 {
        return (Val::Zero(neg), inexact, up);
    }
    let lz = k.leading_zeros() as i32;
    let m = ((k << lz) >> 64) as u64;
    (
        Val::Fin {
            neg,
            e: 127 - lz,
            m,
        },
        inexact,
        up,
    )
}

/// `v` as a `bits`-bit signed integer rounded by `rc`: Some((two's complement value, inexact,
/// rounded up in magnitude)), or None for NaNs, infinities and values out of range (IE; the
/// integer indefinite).
pub fn to_int(v: Val, rc: u16, bits: u32) -> Option<(u64, bool, bool)> {
    match v {
        Val::Zero(_) => Some((0, false, false)),
        Val::Fin { neg, e, m } => {
            if e >= 64 {
                return None;
            }
            let (k, inexact, up) = rbits(neg, (m as u128) << 64, false, 127 - e as i64, rc);
            let lim = 1u128 << (bits - 1);
            if (neg && k > lim) || (!neg && k >= lim) {
                return None;
            }
            let r = if neg {
                (k as u64).wrapping_neg()
            } else {
                k as u64
            };
            Some((r, inexact, up))
        }
        _ => None,
    }
}

/// A finite or infinite `v` (already rounded to `f`) as the bits of IEEE format `f` (F64 or
/// F32). NaNs are the caller's.
pub fn to_ieee(v: Val, f: Fmt) -> u64 {
    let (fb, eb) = (f.p - 1, if f.p == 53 { 11 } else { 8 });
    let bias = f.emax as i64;
    let sign_at = fb + eb;
    match v {
        Val::Zero(n) => (n as u64) << sign_at,
        Val::Inf(n) => (n as u64) << sign_at | ((1u64 << eb) - 1) << fb,
        Val::Fin { neg, e, m } => {
            let s = (neg as u64) << sign_at;
            if e >= f.emin {
                let frac = (m << 1) >> (64 - fb);
                s | ((e as i64 + bias) as u64) << fb | frac
            } else {
                // denormal: value = m * 2^(e - 63) = frac * 2^lsb_min
                let sh = (f.lsb_min - (e - 63)) as u32;
                s | if sh >= 64 { 0 } else { m >> sh }
            }
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_f64(v: Val) -> f64 {
        let r = round_val(v, F64, 0);
        f64::from_bits(to_ieee(r.v, F64))
    }

    #[test]
    fn round_trips() {
        for x in [
            1.0f64,
            -2.5,
            1e300,
            -1e-300,
            f64::MIN_POSITIVE,
            5e-324,
            f64::MAX,
            0.1,
        ] {
            assert_eq!(to_f64(from_f64(x)).to_bits(), x.to_bits(), "{x}");
            let raw = to_raw(from_f64(x));
            assert_eq!(from_raw(&raw).0, from_f64(x));
        }
        assert_eq!(from_i64(i64::MIN), from_f64(-((1u64 << 63) as f64)));
    }

    fn rnd(r: Res, p: u32, rc: u16) -> Rnd {
        match r {
            Res::Num {
                neg,
                e,
                sig,
                sticky,
            } => round(neg, e, sig, sticky, ext(p), rc),
            Res::Exact(v) => Rnd {
                v,
                inexact: false,
                up: false,
                tiny: false,
                ovf: false,
            },
            _ => panic!("{r:?}"),
        }
    }

    #[test]
    fn double_precision_matches_host() {
        let vals = [
            1.0f64,
            3.0,
            0.1,
            1e10,
            -7.25,
            1.0 / 3.0,
            2.0f64.sqrt(),
            1e-5,
        ];
        for &a in &vals {
            for &b in &vals {
                let (va, vb) = (from_f64(a), from_f64(b));
                assert_eq!(to_f64(rnd(add(va, vb, 0), 53, 0).v), a + b);
                assert_eq!(to_f64(rnd(mul(va, vb), 53, 0).v), a * b);
                assert_eq!(to_f64(rnd(div(va, vb), 53, 0).v), a / b);
                assert_eq!(
                    to_f64(rnd(add(va, vb.negate(), 0), 53, 0).v),
                    a - b,
                    "{a}-{b}"
                );
            }
            if a > 0.0 {
                assert_eq!(to_f64(rnd(sqrt(from_f64(a)), 53, 0).v), a.sqrt());
            }
        }
    }

    #[test]
    fn extended_precision_keeps_bits() {
        // 1/3 at 64 bits: 0xAAAA_AAAA_AAAA_AAAB * 2^-65
        let r = rnd(div(from_f64(1.0), from_f64(3.0)), 64, 0);
        assert_eq!(
            r.v,
            Val::Fin {
                neg: false,
                e: -2,
                m: 0xaaaa_aaaa_aaaa_aaab
            }
        );
        assert!(r.inexact && r.up);
        // toward zero
        let r = rnd(div(from_f64(1.0), from_f64(3.0)), 64, 3);
        assert_eq!(
            r.v,
            Val::Fin {
                neg: false,
                e: -2,
                m: 0xaaaa_aaaa_aaaa_aaaa
            }
        );
        // VarCyFromR8's product: -461168601842738.7904 * 10000 rounds to an integer at 64 bits
        let r = rnd(
            mul(
                from_f64("-461168601842738.7904".parse().unwrap()),
                from_f64(10000.0),
            ),
            64,
            0,
        );
        let (i, _, _) = to_int(r.v, 0, 64).unwrap();
        assert_eq!(i as i64, 0xbfff_ffff_ffff_ff23u64 as i64);
    }

    #[test]
    fn overflow_and_denormals() {
        let big = from_f64(f64::MAX);
        // no overflow in the extended range
        let r = rnd(add(big, big, 0), 53, 0);
        assert!(!r.ovf && !r.inexact);
        let r = round_val(r.v, F64, 0);
        assert!(r.ovf && r.v == Val::Inf(false) && r.up);
        let r = round_val(rnd(add(big, big, 0), 53, 0).v, F64, 3);
        assert!(r.ovf && to_ieee(r.v, F64) == f64::MAX.to_bits() && !r.up);
        // a double denormal is exact and normal in the register
        let d = from_f64(5e-324);
        let r = round_val(d, F64, 0);
        assert!(!r.inexact && to_ieee(r.v, F64) == 1);
        // half the smallest denormal rounds to even (zero), UE
        let r = rnd(mul(d, from_f64(0.5)), 64, 0);
        let s = round_val(r.v, F64, 0);
        assert!(s.inexact && s.tiny && s.v == Val::Zero(false));
        // the extended format's own denormals
        let tiny = Val::Fin {
            neg: false,
            e: -16400,
            m: 0x8000_0000_0000_0001,
        };
        let r = round_val(tiny, ext(64), 0);
        assert!(r.tiny && r.inexact);
        let raw = to_raw(r.v);
        assert_eq!(&raw[8..], &[0, 0]);
        assert_eq!(from_raw(&raw).0, r.v);
    }

    #[test]
    fn integers() {
        assert_eq!(to_int(from_f64(2.5), 0, 32), Some((2, true, false)));
        assert_eq!(to_int(from_f64(3.5), 0, 32), Some((4, true, true)));
        assert_eq!(
            to_int(from_f64(-2.5), 1, 32),
            Some(((-3i64) as u64, true, true))
        );
        assert_eq!(
            to_int(from_f64(-2.5), 3, 16),
            Some(((-2i64) as u64, true, false))
        );
        assert_eq!(to_int(from_f64(2147483648.0), 0, 32), None);
        assert_eq!(
            to_int(from_f64(-2147483648.0), 0, 32),
            Some(((-2147483648i64) as u64, false, false))
        );
        assert_eq!(
            round_int(from_f64(-0.25), 0),
            (Val::Zero(true), true, false)
        );
        assert_eq!(round_int(from_f64(0.75), 2), (from_f64(1.0), true, true));
    }

    #[test]
    fn compares() {
        assert_eq!(cmp(Val::Zero(true), Val::Zero(false)), 0);
        assert_eq!(cmp(from_f64(-1.0), from_f64(1.0)), -1);
        assert_eq!(cmp(from_f64(-1.0), from_f64(-2.0)), 1);
        assert_eq!(cmp(Val::Inf(true), from_f64(-1e300)), -1);
        assert_eq!(cmp(Val::Zero(false), from_f64(-1e-300)), 1);
        assert_eq!(cmp(from_f64(2.0), from_f64(2.0)), 0);
    }
}
