//! Double-double arithmetic (a value as the unevaluated sum hi + lo of two doubles, |lo| at
//! most half an ulp of hi, about 106 bits) for the x87 transcendentals that must be accurate
//! to the 64-bit extended format: F2XM1 and FYL2X (`X87_TRANS80`). TwoSum and the FMA
//! product residual are error-free (Knuth; Dekker; Joldes, Muller and Popescu, TOMS 2017);
//! division by two Newton-style corrections (as Bailey's QD library). Written from those papers.

use super::f80::{self, Fmt, Rnd, Val};
use std::ops::{Add, Div, Mul, Neg, Sub};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Dd(pub f64, pub f64);

fn two_sum(a: f64, b: f64) -> (f64, f64) {
    let s = a + b;
    let bb = s - a;
    (s, (a - (s - bb)) + (b - bb))
}

fn quick_two_sum(a: f64, b: f64) -> Dd {
    let s = a + b;
    Dd(s, b - (s - a))
}

impl Add for Dd {
    type Output = Dd;

    fn add(self, b: Dd) -> Dd {
        let (s, e) = two_sum(self.0, b.0);
        let (t, f) = two_sum(self.1, b.1);
        let r = quick_two_sum(s, e + t);
        quick_two_sum(r.0, r.1 + f)
    }
}

impl Neg for Dd {
    type Output = Dd;

    fn neg(self) -> Dd {
        Dd(-self.0, -self.1)
    }
}

impl Sub for Dd {
    type Output = Dd;

    fn sub(self, b: Dd) -> Dd {
        self + -b
    }
}

impl Mul for Dd {
    type Output = Dd;

    fn mul(self, b: Dd) -> Dd {
        let p = self.0 * b.0;
        let e = self.0.mul_add(b.0, -p);
        quick_two_sum(p, e + (self.0 * b.1 + self.1 * b.0))
    }
}

impl Div for Dd {
    type Output = Dd;

    fn div(self, b: Dd) -> Dd {
        let q1 = self.0 / b.0;
        let r = self - b.mul_f(q1);
        let q2 = r.0 / b.0;
        let r = r - b.mul_f(q2);
        let q3 = r.0 / b.0;
        quick_two_sum(q1, q2) + Dd::from(q3)
    }
}

impl Dd {
    pub fn from(x: f64) -> Dd {
        Dd(x, 0.0)
    }

    pub fn mul_f(self, b: f64) -> Dd {
        self * Dd::from(b)
    }

    /// 2^k (exact; no overflow for the ranges used here).
    fn scale(self, k: i32) -> Dd {
        let f = 2f64.powi(k);
        Dd(self.0 * f, self.1 * f)
    }
}

/// ln 2 and log2(e) to about 107 bits (checked against their series in the tests).
pub const LN2: Dd = Dd(
    f64::from_bits(0x3fe6_2e42_fefa_39ef),
    f64::from_bits(0x3c7a_bc9e_3b39_803f),
);
pub const LOG2E: Dd = Dd(
    f64::from_bits(0x3ff7_1547_652b_82fe),
    f64::from_bits(0x3c77_77d0_ffda_0d24),
);

/// A 64-bit significand m (bit 63 set) as m * 2^-63, in [1, 2), exactly.
pub fn sig(m: u64) -> Dd {
    let hi = (m >> 11) as f64 * 2f64.powi(-52);
    let lo = (m & 0x7ff) as f64 * 2f64.powi(-63);
    Dd(hi, lo)
}

/// ln(m) for m in [1/sqrt 2, sqrt 2]: 2 atanh(s), s = (m - 1) / (m + 1), |s| <= 0.172.
pub fn ln_near1(m: Dd) -> Dd {
    let one = Dd::from(1.0);
    let s = m.sub(one).div(m.add(one));
    let s2 = s.mul(s);
    let mut term = s;
    let mut sum = s;
    let mut k = 1.0;
    loop {
        term = term.mul(s2);
        k += 2.0;
        let t = term.div(Dd::from(k));
        sum = sum.add(t);
        if t.0.abs() <= sum.0.abs() * 2f64.powi(-110) {
            break;
        }
    }
    sum.scale(1)
}

/// log2 of the finite positive (-1)^0 * m * 2^(e - 63): (the integer part's E, the rest as a
/// double-double), log2 x = E + rest, |rest| <= 1/2.
pub fn log2(e: i32, m: u64) -> (i32, Dd) {
    let mut x = sig(m);
    let mut ex = e;
    if m > 0xb504_f333_f9de_6484 {
        x = x.scale(-1);
        ex += 1;
    }
    (ex, ln_near1(x).mul(LOG2E))
}

/// 2^x - 1 for |x| <= 1 (x a double-double): t = x ln 2 halved 8 times, expm1's series, then
/// expm1(2u) = expm1(u) (expm1(u) + 2) eight times (no cancellation for small x).
pub fn exp2m1(x: Dd) -> Dd {
    let r = x.mul(LN2).scale(-8);
    let mut term = r;
    let mut sum = r;
    let mut k = 1.0;
    loop {
        k += 1.0;
        term = term.mul(r).div(Dd::from(k));
        sum = sum.add(term);
        if term.0.abs() <= sum.0.abs() * 2f64.powi(-110) || term.0 == 0.0 {
            break;
        }
    }
    for _ in 0..8 {
        sum = sum.mul(sum.add(Dd::from(2.0)));
    }
    sum
}

/// (-1)^neg-free double-double v times 2^k rounded to format f by rc: None when v is zero.
pub fn round(v: Dd, k: i32, f: Fmt, rc: u16) -> Option<Rnd> {
    if v.0 == 0.0 {
        return None;
    }
    let parts = |x: f64| -> (i128, i32) {
        let b = x.to_bits();
        let ef = (b >> 52 & 0x7ff) as i32;
        let frac = (b & ((1 << 52) - 1)) as i128;
        let (m, e) = if ef == 0 {
            (frac, -1074)
        } else {
            (frac | 1 << 52, ef - 1075)
        };
        (if x < 0.0 { -m } else { m }, e)
    };
    let (mh, eh) = parts(v.0);
    let base = eh - 74;
    let mut sum = mh << 74;
    let mut sticky = false;
    if v.1 != 0.0 {
        let (ml, el) = parts(v.1);
        let d = el - base;
        if d >= 0 {
            sum += ml << d;
        } else if d > -127 {
            let s = -d as u32;
            let a = ml.unsigned_abs();
            let kept = (a >> s) as i128;
            let lost = a & ((1u128 << s) - 1) != 0;
            if ml < 0 {
                sum -= kept;
                if lost {
                    sum -= 1;
                }
            } else {
                sum += kept;
            }
            sticky = lost;
        } else {
            if ml < 0 {
                sum -= 1;
            }
            sticky = true;
        }
    }
    let neg = sum < 0;
    let sig = sum.unsigned_abs();
    Some(f80::round(neg, base + 127 + k, sig, sticky, f, rc))
}

/// The extended format at 64 bits.
pub const EXT64: Fmt = f80::ext(64);

/// Val as a double-double times 2^k: (m * 2^-63, e) for a finite value.
pub fn val(v: Val) -> Option<(bool, Dd, i32)> {
    match v {
        Val::Fin { neg, e, m } => Some((neg, sig(m), e)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_match_their_series() {
        // ln 2 = 2 atanh(1/3)
        let s = Dd::from(1.0).div(Dd::from(3.0));
        let s2 = s.mul(s);
        let (mut term, mut sum, mut k) = (s, s, 1.0);
        for _ in 0..80 {
            term = term.mul(s2);
            k += 2.0;
            sum = sum.add(term.div(Dd::from(k)));
        }
        let ln2 = sum.scale(1);
        assert_eq!(ln2.0, LN2.0);
        assert!((ln2.1 - LN2.1).abs() <= LN2.1.abs() * 1e-12, "{ln2:?}");
        let l2e = Dd::from(1.0).div(LN2);
        assert_eq!(l2e.0, LOG2E.0);
        assert!((l2e.1 - LOG2E.1).abs() <= LOG2E.1.abs() * 1e-12, "{l2e:?}");
    }

    #[test]
    fn exp2m1_and_log2_round_trip() {
        for &x in &[0.5f64, -0.5, 0.25, 1e-10, -0.999, 0.75] {
            let r = exp2m1(Dd::from(x));
            let want = (x * std::f64::consts::LN_2).exp_m1();
            assert!((r.0 - want).abs() <= r.0.abs() * 1e-15, "{x}");
        }
        // 10 = 1.25 * 2^3: 2^(log2 10 - 3) = 1.25 to about 2^-100
        let (e, rest) = log2(3, 0xa000_0000_0000_0000);
        assert_eq!(e, 3);
        let back = exp2m1(rest).add(Dd::from(1.0));
        assert!(back.sub(Dd::from(1.25)).0.abs() < 1e-29, "{back:?}");
    }
}
