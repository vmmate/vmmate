// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! exp, exp2, log, log2, log10, pow and their `float` forms: Wine 11's libs/musl/src/math
//! exp.c, exp2.c, log.c, log2.c, log10.c, pow.c, expf.c, exp2f.c, logf.c, log2f.c, log10f.c,
//! powf.c (ARM optimized-routines and fdlibm; notices in [`super`]).

#![allow(
    clippy::excessive_precision,
    clippy::approx_constant,
    reason = "the C sources' literals, as written"
)]

use super::data::*;
use super::{fl, mla, mlaf, p2, p2f, round_bits};

const fn top12(x: f64) -> u32 {
    (x.to_bits() >> 52) as u32
}

const fn top12f(x: f32) -> u32 {
    x.to_bits() >> 20
}

const EXP_N: u64 = 128;

/// `exp(x)` (exp.c `__exp` with Wine's `math_error`).
pub(super) fn exp(x: f64) -> Option<f64> {
    if x.is_nan() {
        return None;
    }
    let mut abstop = top12(x) & 0x7ff;
    if abstop.wrapping_sub(top12(p2(-54))) >= top12(512.0) - top12(p2(-54)) {
        if abstop.wrapping_sub(top12(p2(-54))) >= 0x8000_0000 {
            return Some(1.0 + x);
        }
        if abstop >= top12(1024.0) {
            if x == f64::NEG_INFINITY {
                return Some(0.0);
            }
            if abstop >= top12(f64::INFINITY) {
                return Some(1.0 + x);
            }
            return None;
        }
        abstop = 0;
    }
    let z = EXP_INVLN2N * x;
    let kd = round_bits(z);
    let ki = kd as i64 as u64;
    let r = mla(kd, EXP_NEGLN2LON, mla(kd, EXP_NEGLN2HIN, x));
    let idx = (2 * (ki % EXP_N)) as usize;
    let top = ki << (52 - 7);
    let tail = f64::from_bits(EXP_TAB[idx]);
    let sbits = EXP_TAB[idx + 1].wrapping_add(top);
    let tmp = exp_tmp(tail, r);
    if abstop == 0 {
        return exp_special(tmp, sbits, ki);
    }
    let scale = f64::from_bits(sbits);
    Some(mla(scale, tmp, scale))
}

/// `tail + r + r2*(C2 + r*C3) + r2*r2*(C4 + r*C5)` with clang's fusion.
fn exp_tmp(tail: f64, r: f64) -> f64 {
    let r2 = r * r;
    mla(
        r2 * r2,
        mla(r, EXP_POLY[3], EXP_POLY[2]),
        mla(r2, mla(r, EXP_POLY[1], EXP_POLY[0]), tail + r),
    )
}

/// exp.c `specialcase`: the scale overflows or underflows. Overflow to infinity and every
/// subnormal result call `math_error` (declined).
fn exp_special(tmp: f64, mut sbits: u64, ki: u64) -> Option<f64> {
    if ki & 0x8000_0000 == 0 {
        sbits = sbits.wrapping_sub(1009u64 << 52);
        let scale = f64::from_bits(sbits);
        let y = p2(1009) * mla(scale, tmp, scale);
        if y.is_infinite() {
            return None;
        }
        return Some(y);
    }
    sbits = sbits.wrapping_add(1022u64 << 52);
    let scale = f64::from_bits(sbits);
    let y = mla(scale, tmp, scale);
    if y < 1.0 {
        return None;
    }
    Some(p2(-1022) * y)
}

/// `exp2(x)` (exp2.c). Overflow and underflow to zero above -2^31 set errno (declined); below
/// -2^31 Wine returns 0 quietly.
pub(super) fn exp2(x: f64) -> Option<f64> {
    if x.is_nan() {
        return None;
    }
    let mut abstop = top12(x) & 0x7ff;
    if abstop.wrapping_sub(top12(p2(-54))) >= top12(512.0) - top12(p2(-54)) {
        if abstop.wrapping_sub(top12(p2(-54))) >= 0x8000_0000 {
            return Some(1.0 + x);
        }
        if abstop >= top12(1024.0) {
            if x == f64::NEG_INFINITY {
                return Some(0.0);
            }
            if abstop >= top12(f64::INFINITY) {
                return Some(1.0 + x);
            }
            if x.to_bits() >> 63 == 0 {
                return None;
            }
            if x <= -2147483648.0 {
                return Some(0.0);
            }
            if x.to_bits() >= (-1075.0f64).to_bits() {
                return None;
            }
        }
        if x.to_bits() << 1 > 928.0f64.to_bits() << 1 {
            abstop = 0;
        }
    }
    let kd = x + EXP2_SHIFT;
    let ki = kd.to_bits();
    let kd = kd - EXP2_SHIFT;
    let r = x - kd;
    let idx = (2 * (ki % EXP_N)) as usize;
    let top = ki << (52 - 7);
    let tail = f64::from_bits(EXP_TAB[idx]);
    let sbits = EXP_TAB[idx + 1].wrapping_add(top);
    let r2 = r * r;
    let c = &EXP2_POLY;
    let tmp = mla(
        r2 * r2,
        mla(r, c[4], c[3]),
        mla(r2, mla(r, c[2], c[1]), mla(r, c[0], tail)),
    );
    if abstop == 0 {
        return Some(exp2_special(tmp, sbits, ki));
    }
    let scale = f64::from_bits(sbits);
    Some(mla(scale, tmp, scale))
}

/// exp2.c `specialcase` (no errno on this path).
fn exp2_special(tmp: f64, mut sbits: u64, ki: u64) -> f64 {
    if ki & 0x8000_0000 == 0 {
        sbits = sbits.wrapping_sub(1u64 << 52);
        let scale = f64::from_bits(sbits);
        return 2.0 * mla(scale, tmp, scale);
    }
    sbits = sbits.wrapping_add(1022u64 << 52);
    let scale = f64::from_bits(sbits);
    let mut y = mla(scale, tmp, scale);
    if y < 1.0 {
        let lo = mla(scale, tmp, scale - y);
        let hi = 1.0 + y;
        let lo = 1.0 - hi + y + lo;
        y = (hi + lo) - 1.0;
        if y == 0.0 {
            y = 0.0;
        }
    }
    p2(-1022) * y
}

/// `log(x)` (log.c).
pub(super) fn log(x: f64) -> Option<f64> {
    if x.is_nan() {
        return None;
    }
    let mut ix = x.to_bits();
    let top = (ix >> 48) as u32;
    let lo_b = (1.0 - p2(-4)).to_bits();
    let hi_b = (1.0 + f64::from_bits(0x3fb0_9000_0000_0000)).to_bits();
    if ix.wrapping_sub(lo_b) < hi_b - lo_b {
        if ix == 1.0f64.to_bits() {
            return Some(0.0);
        }
        let b = &LOG_POLY1;
        let r = x - 1.0;
        let r2 = r * r;
        let r3 = r * r2;
        let q3 = mla(r3, b[10], mla(r2, b[9], mla(r, b[8], b[7])));
        let q2 = mla(r3, q3, mla(r2, b[6], mla(r, b[5], b[4])));
        let q1 = mla(r3, q2, mla(r2, b[3], mla(r, b[2], b[1])));
        let mut y = r3 * q1;
        let w = r * p2(27);
        let rhi = r + w - w;
        let rlo = r - rhi;
        let w = rhi * rhi * b[0];
        let hi = r + w;
        let mut lo = r - hi + w;
        lo = mla(b[0] * rlo, rhi + r, lo);
        y += lo;
        y += hi;
        return Some(y);
    }
    if top.wrapping_sub(0x0010) >= 0x7ff0 - 0x0010 {
        if ix << 1 == 0 {
            return None;
        }
        if ix == f64::INFINITY.to_bits() {
            return Some(x);
        }
        if top & 0x8000 != 0 {
            return None;
        }
        ix = (x * p2(52)).to_bits();
        ix = ix.wrapping_sub(52u64 << 52);
    }
    let tmp = ix.wrapping_sub(0x3fe6_0000_0000_0000);
    let i = ((tmp >> (52 - 7)) % 128) as usize;
    let k = ((tmp as i64) >> 52) as i32;
    let iz = ix.wrapping_sub(tmp & 0xfffu64 << 52);
    let invc = LOG_TAB[2 * i];
    let logc = LOG_TAB[2 * i + 1];
    let z = f64::from_bits(iz);
    let r = (z - LOG_TAB2[2 * i] - LOG_TAB2[2 * i + 1]) * invc;
    let kd = f64::from(k);
    let w = mla(kd, LOG_LN2HI, logc);
    let hi = w + r;
    let lo = mla(kd, LOG_LN2LO, w - hi + r);
    let r2 = r * r;
    let a = &LOG_POLY;
    let p = mla(r2, mla(r, a[4], a[3]), mla(r, a[2], a[1]));
    Some(mla(r * r2, p, mla(r2, a[0], lo)) + hi)
}

/// `log2(x)` (log2.c). Zero and negative arguments set errno (declined).
pub(super) fn log2(x: f64) -> Option<f64> {
    if x.is_nan() {
        return None;
    }
    let mut ix = x.to_bits();
    let top = (ix >> 48) as u32;
    let lo_b = (1.0 - f64::from_bits(0x3fa5_b510_0000_0000)).to_bits();
    let hi_b = (1.0 + f64::from_bits(0x3fa6_ab20_0000_0000)).to_bits();
    let b = &LOG2_POLY1;
    if ix.wrapping_sub(lo_b) < hi_b - lo_b {
        if ix == 1.0f64.to_bits() {
            return Some(0.0);
        }
        let r = x - 1.0;
        let (hi, mut lo);
        let rhi = f64::from_bits(r.to_bits() & u64::MAX << 32);
        let rlo = r - rhi;
        hi = rhi * LOG2_INVLN2HI;
        lo = rlo * LOG2_INVLN2HI + r * LOG2_INVLN2LO;

        let r2 = r * r;
        let r4 = r2 * r2;
        let p = r2 * mla(r, b[1], b[0]);
        let mut y = hi + p;
        lo += hi - y + p;
        let q2 = mla(r2, mla(r, b[9], b[8]), mla(r, b[7], b[6]));
        let q1 = mla(r4, q2, mla(r2, mla(r, b[5], b[4]), mla(r, b[3], b[2])));
        lo = mla(r4, q1, lo);
        y += lo;
        return Some(y);
    }
    if top.wrapping_sub(0x0010) >= 0x7ff0 - 0x0010 {
        if ix << 1 == 0 {
            return None;
        }
        if ix == f64::INFINITY.to_bits() {
            return Some(x);
        }
        if top & 0x8000 != 0 {
            return None;
        }
        ix = (x * p2(52)).to_bits();
        ix = ix.wrapping_sub(52u64 << 52);
    }
    let tmp = ix.wrapping_sub(0x3fe6_0000_0000_0000);
    let i = ((tmp >> (52 - 6)) % 64) as usize;
    let k = ((tmp as i64) >> 52) as i32;
    let iz = ix.wrapping_sub(tmp & 0xfffu64 << 52);
    let invc = LOG2_TAB[2 * i];
    let logc = LOG2_TAB[2 * i + 1];
    let z = f64::from_bits(iz);
    let kd = f64::from(k);
    let (r, t1, t2);
    r = (z - LOG2_TAB2[2 * i] - LOG2_TAB2[2 * i + 1]) * invc;
    let rhi = f64::from_bits(r.to_bits() & u64::MAX << 32);
    let rlo = r - rhi;
    t1 = rhi * LOG2_INVLN2HI;
    t2 = rlo * LOG2_INVLN2HI + r * LOG2_INVLN2LO;

    let t3 = kd + logc;
    let hi = t3 + t1;
    let lo = t3 - hi + t1 + t2;
    let r2 = r * r;
    let r4 = r2 * r2;
    let a = &LOG2_POLY;
    let p = mla(
        r4,
        mla(r, a[5], a[4]),
        mla(r2, mla(r, a[3], a[2]), mla(r, a[1], a[0])),
    );
    Some(mla(r2, p, lo) + hi)
}

/// `log10(x)` (log10.c, fdlibm).
pub(super) fn log10(x: f64) -> Option<f64> {
    const IVLN10HI: f64 = 4.34294481878168880939e-01;
    const IVLN10LO: f64 = 2.50829467116452752298e-11;
    const LOG10_2HI: f64 = 3.01029995663611771306e-01;
    const LOG10_2LO: f64 = 3.69423907715893078616e-13;
    const LG: [f64; 7] = [
        6.666666666666735130e-01,
        3.999999999940941908e-01,
        2.857142874366239149e-01,
        2.222219843214978396e-01,
        1.818357216161805012e-01,
        1.531383769920937332e-01,
        1.479819860511658591e-01,
    ];
    if x.is_nan() {
        return None;
    }
    let mut u = x.to_bits();
    let mut hx = (u >> 32) as u32;
    let mut k = 0i32;
    let mut x = x;
    if hx < 0x0010_0000 || hx >> 31 != 0 {
        if u << 1 == 0 {
            return None;
        }
        if hx >> 31 != 0 {
            return None;
        }
        k -= 54;
        x *= p2(54);
        u = x.to_bits();
        hx = (u >> 32) as u32;
    } else if hx >= 0x7ff0_0000 {
        return Some(x);
    } else if hx == 0x3ff0_0000 && u << 32 == 0 {
        return Some(0.0);
    }
    hx = hx.wrapping_add(0x3ff0_0000 - 0x3fe6_a09e);
    k += (hx >> 20) as i32 - 0x3ff;
    hx = (hx & 0x000f_ffff) + 0x3fe6_a09e;
    u = (u64::from(hx) << 32) | (u & 0xffff_ffff);
    x = f64::from_bits(u);
    let f = x - 1.0;
    let hfsq = 0.5 * f * f;
    let s = f / (2.0 + f);
    let z = s * s;
    let w = z * z;
    let t1 = w * mla(w, mla(w, LG[5], LG[3]), LG[1]);
    let t2 = z * mla(w, mla(w, mla(w, LG[6], LG[4]), LG[2]), LG[0]);
    let r = t2 + t1;
    let hi = f - hfsq;
    let hi = f64::from_bits(hi.to_bits() & u64::MAX << 32);
    let lo = mla(s, hfsq + r, f - hi - hfsq);
    let mut val_hi = hi * IVLN10HI;
    let dk = f64::from(k);
    let y = dk * LOG10_2HI;
    let mut val_lo = mla(lo, IVLN10HI, mla(dk, LOG10_2LO, (lo + hi) * IVLN10LO));
    let w = y + val_hi;
    val_lo += (y - w) + val_hi;
    val_hi = w;
    Some(val_lo + val_hi)
}

/// pow.c `log_inline`: log(x) as hi + tail, about 2^-68 relative.
fn pow_log(ix: u64) -> (f64, f64) {
    let tmp = ix.wrapping_sub(0x3fe6_9555_0000_0000);
    let i = ((tmp >> (52 - 7)) % 128) as usize;
    let k = ((tmp as i64) >> 52) as i32;
    let iz = ix.wrapping_sub(tmp & 0xfffu64 << 52);
    let z = f64::from_bits(iz);
    let kd = f64::from(k);
    let invc = POW_TAB[4 * i];
    let logc = POW_TAB[4 * i + 2];
    let logctail = POW_TAB[4 * i + 3];
    let a = &POW_POLY;
    let (r, rhi, rlo);
    let zhi = f64::from_bits(iz.wrapping_add(1u64 << 31) & u64::MAX << 32);
    let zlo = z - zhi;
    rhi = zhi * invc - 1.0;
    rlo = zlo * invc;
    r = rhi + rlo;

    let t1 = mla(kd, POW_LN2HI, logc);
    let t2 = t1 + r;
    let lo1 = mla(kd, POW_LN2LO, logctail);
    let lo2 = t1 - t2 + r;
    let ar = a[0] * r;
    let ar2 = r * ar;
    let ar3 = r * ar2;
    let (hi, lo3, lo4);
    let arhi = a[0] * rhi;
    let arhi2 = rhi * arhi;
    hi = t2 + arhi2;
    lo3 = rlo * (ar + arhi);
    lo4 = t2 - hi + arhi2;

    let p = ar3
        * mla(
            ar2,
            mla(ar2, mla(r, a[6], a[5]), mla(r, a[4], a[3])),
            mla(r, a[2], a[1]),
        );
    let lo = lo1 + lo2 + lo3 + lo4 + p;
    let y = hi + lo;
    (y, hi - y + lo)
}

const POW_SIGN_BIAS: u64 = 0x800 << 7;

/// pow.c `exp_inline`: exp(x + xtail) with the result's sign in `sign_bias`.
fn pow_exp(x: f64, xtail: f64, sign_bias: u64) -> Option<f64> {
    let mut abstop = top12(x) & 0x7ff;
    if abstop.wrapping_sub(top12(p2(-54))) >= top12(512.0) - top12(p2(-54)) {
        if abstop.wrapping_sub(top12(p2(-54))) >= 0x8000_0000 {
            let one = 1.0 + x;
            return Some(if sign_bias != 0 { -one } else { one });
        }
        if abstop >= top12(1024.0) {
            return None;
        }
        abstop = 0;
    }
    let z = EXP_INVLN2N * x;
    let kd = round_bits(z);
    let ki = kd as i64 as u64;
    let mut r = mla(kd, EXP_NEGLN2LON, mla(kd, EXP_NEGLN2HIN, x));
    r += xtail;
    let idx = (2 * (ki % EXP_N)) as usize;
    let top = ki.wrapping_add(sign_bias) << (52 - 7);
    let tail = f64::from_bits(EXP_TAB[idx]);
    let mut sbits = EXP_TAB[idx + 1].wrapping_add(top);
    let tmp = exp_tmp(tail, r);
    if abstop == 0 {
        if ki & 0x8000_0000 == 0 {
            sbits = sbits.wrapping_sub(1009u64 << 52);
            let scale = f64::from_bits(sbits);
            let y = p2(1009) * mla(scale, tmp, scale);
            return if y.is_infinite() { None } else { Some(y) };
        }
        sbits = sbits.wrapping_add(1022u64 << 52);
        let scale = f64::from_bits(sbits);
        let y = mla(scale, tmp, scale);
        if y.abs() < 1.0 {
            return None;
        }
        return Some(p2(-1022) * y);
    }
    let scale = f64::from_bits(sbits);
    Some(mla(scale, tmp, scale))
}

/// 0 if iy is not an integer, 1 if odd, 2 if even.
fn checkint(iy: u64) -> i32 {
    let e = (iy >> 52 & 0x7ff) as i32;
    if e < 0x3ff {
        return 0;
    }
    if e > 0x3ff + 52 {
        return 2;
    }
    if iy & ((1u64 << (0x3ff + 52 - e)) - 1) != 0 {
        return 0;
    }
    if iy & (1u64 << (0x3ff + 52 - e)) != 0 {
        return 1;
    }
    2
}

fn zeroinfnan(i: u64) -> bool {
    (i << 1).wrapping_sub(1) >= 2 * f64::INFINITY.to_bits() - 1
}

/// `pow(x, y)` (pow.c).
pub(super) fn pow(x: f64, y: f64) -> Option<f64> {
    if x.is_nan() || y.is_nan() {
        return None;
    }
    let mut sign_bias = 0;
    let mut ix = x.to_bits();
    let iy = y.to_bits();
    let mut topx = top12(x);
    let topy = top12(y);
    if topx.wrapping_sub(0x001) >= 0x7ff - 0x001
        || (topy & 0x7ff).wrapping_sub(0x3be) >= 0x43e - 0x3be
    {
        if zeroinfnan(iy) {
            if iy << 1 == 0 {
                return Some(1.0);
            }
            if ix == 1.0f64.to_bits() {
                return Some(1.0);
            }
            if ix << 1 == 1.0f64.to_bits() << 1 {
                return Some(1.0);
            }
            if (ix << 1 < 1.0f64.to_bits() << 1) == (iy >> 63 == 0) {
                return Some(0.0);
            }
            return Some(y * y);
        }
        if zeroinfnan(ix) {
            let mut x2 = x * x;
            if ix >> 63 != 0 && checkint(iy) == 1 {
                x2 = -x2;
            }
            if iy >> 63 != 0 && x2 == 0.0 {
                return None;
            }
            return Some(if iy >> 63 != 0 { 1.0 / x2 } else { x2 });
        }
        if ix >> 63 != 0 {
            match checkint(iy) {
                0 => return None,
                1 => sign_bias = POW_SIGN_BIAS,
                _ => {}
            }
            ix &= 0x7fff_ffff_ffff_ffff;
            topx &= 0x7ff;
        }
        if (topy & 0x7ff).wrapping_sub(0x3be) >= 0x43e - 0x3be {
            if ix == 1.0f64.to_bits() {
                return Some(1.0);
            }
            if (topy & 0x7ff) < 0x3be {
                return Some(if ix > 1.0f64.to_bits() {
                    1.0 + y
                } else {
                    1.0 - y
                });
            }
            return None;
        }
        if topx == 0 {
            ix = (x * p2(52)).to_bits();
            ix &= 0x7fff_ffff_ffff_ffff;
            ix = ix.wrapping_sub(52u64 << 52);
        }
    }
    let (hi, lo) = pow_log(ix);
    let (ehi, elo);
    let yhi = f64::from_bits(iy & u64::MAX << 27);
    let ylo = y - yhi;
    let lhi = f64::from_bits(hi.to_bits() & u64::MAX << 27);
    let llo = hi - lhi + lo;
    ehi = yhi * lhi;
    elo = ylo * lhi + y * llo;

    pow_exp(ehi, elo, sign_bias)
}

const EXP2F_N: u64 = 32;

/// The exp2f table step shared by expf, exp2f and powf: s * (1 + poly(r)).
fn exp2f_eval(r: f64, ki: u64, sign_bias: u64, c: &[f64; 3]) -> f32 {
    let mut t = EXP2F_TAB[(ki % EXP2F_N) as usize];
    t = t.wrapping_add(ki.wrapping_add(sign_bias) << (52 - 5));
    let s = f64::from_bits(t);
    let z = mla(c[0], r, c[1]);
    let r2 = r * r;
    let y = mla(c[2], r, 1.0);
    let y = mla(z, r2, y);
    (y * s) as f32
}

/// `expf(x)` (expf.c).
pub(super) fn expf(x: f32) -> Option<f32> {
    if x.is_nan() {
        return None;
    }
    let xd = f64::from(x);
    let abstop = top12f(x) & 0x7ff;
    if abstop >= top12f(88.0) {
        if x == f32::NEG_INFINITY {
            return Some(0.0);
        }
        if abstop >= top12f(f32::INFINITY) {
            return Some(x + x);
        }
        if x > f32::from_bits(0x42b1_7217) || x < f32::from_bits(0xc2cf_f1b4) {
            return None;
        }
    }
    let z = EXP2F_INVLN2_SCALED * xd;
    let kd = round_bits(z);
    let ki = kd as i64 as u64;
    Some(exp2f_eval(z - kd, ki, 0, &EXP2F_POLY_SCALED))
}

/// `exp2f(x)` (exp2f.c). Overflow sets errno (declined); x <= -150 is 0 without errno.
pub(super) fn exp2f(x: f32) -> Option<f32> {
    if x.is_nan() {
        return None;
    }
    let xd = f64::from(x);
    let abstop = top12f(x) & 0x7ff;
    if abstop >= top12f(128.0) {
        if x == f32::NEG_INFINITY {
            return Some(0.0);
        }
        if abstop >= top12f(f32::INFINITY) {
            return Some(x + x);
        }
        if x > 0.0 {
            return None;
        }
        if x <= -150.0 {
            return Some(0.0);
        }
    }
    let kd = xd + EXP2F_SHIFT_SCALED;
    let ki = kd.to_bits();
    let kd = kd - EXP2F_SHIFT_SCALED;
    Some(exp2f_eval(xd - kd, ki, 0, &EXP2F_POLY))
}

/// `logf(x)` (logf.c).
pub(super) fn logf(x: f32) -> Option<f32> {
    if x.is_nan() {
        return None;
    }
    let mut ix = x.to_bits();
    if ix == 0x3f80_0000 {
        return Some(0.0);
    }
    if ix.wrapping_sub(0x0080_0000) >= 0x7f80_0000 - 0x0080_0000 {
        if ix << 1 == 0 || ix & 0x8000_0000 != 0 {
            return None;
        }
        if ix == 0x7f80_0000 {
            return Some(x);
        }
        ix = (x * p2f(23)).to_bits();
        ix = ix.wrapping_sub(23 << 23);
    }
    let tmp = ix.wrapping_sub(0x3f33_0000);
    let i = ((tmp >> (23 - 4)) % 16) as usize;
    let k = (tmp as i32) >> 23;
    let iz = ix.wrapping_sub(tmp & 0x1ff << 23);
    let invc = LOGF_TAB[2 * i];
    let logc = LOGF_TAB[2 * i + 1];
    let z = f64::from(f32::from_bits(iz));
    let r = mla(z, invc, -1.0);
    let y0 = mla(f64::from(k), LOGF_LN2, logc);
    let r2 = r * r;
    let a = &LOGF_POLY;
    let y = mla(a[1], r, a[2]);
    let y = mla(a[0], r2, y);
    Some(mla(y, r2, y0 + r) as f32)
}

/// `log2f(x)` (log2f.c). Zero and negative arguments set errno (declined).
pub(super) fn log2f(x: f32) -> Option<f32> {
    if x.is_nan() {
        return None;
    }
    let mut ix = x.to_bits();
    if ix == 0x3f80_0000 {
        return Some(0.0);
    }
    if ix.wrapping_sub(0x0080_0000) >= 0x7f80_0000 - 0x0080_0000 {
        if ix << 1 == 0 || ix & 0x8000_0000 != 0 {
            return None;
        }
        if ix == 0x7f80_0000 {
            return Some(x);
        }
        ix = (x * p2f(23)).to_bits();
        ix = ix.wrapping_sub(23 << 23);
    }
    let tmp = ix.wrapping_sub(0x3f33_0000);
    let i = ((tmp >> (23 - 4)) % 16) as usize;
    let top = tmp & 0xff80_0000;
    let iz = ix.wrapping_sub(top);
    let k = (tmp as i32) >> 23;
    let invc = LOG2F_TAB[2 * i];
    let logc = LOG2F_TAB[2 * i + 1];
    let z = f64::from(f32::from_bits(iz));
    let r = mla(z, invc, -1.0);
    let y0 = logc + f64::from(k);
    let r2 = r * r;
    let a = &LOG2F_POLY;
    let y = mla(a[1], r, a[2]);
    let y = mla(a[0], r2, y);
    let p = mla(a[3], r, y0);
    Some(mla(y, r2, p) as f32)
}

/// `log10f(x)` (log10f.c, fdlibm, in `float`).
pub(super) fn log10f(x: f32) -> Option<f32> {
    const IVLN10HI: f32 = fl(4.3432617188e-01);
    const IVLN10LO: f32 = fl(-3.1689971365e-05);
    const LOG10_2HI: f32 = fl(3.0102920532e-01);
    const LOG10_2LO: f32 = fl(7.9034151668e-07);
    const LG1: f32 = f32::from_bits(0x3f2a_aaaa);
    const LG2: f32 = f32::from_bits(0x3ecc_ce13);
    const LG3: f32 = f32::from_bits(0x3e91_e9ee);
    const LG4: f32 = f32::from_bits(0x3e78_9e26);
    if x.is_nan() {
        return None;
    }
    let mut ix = x.to_bits();
    let mut k = 0i32;
    let mut x = x;
    if ix < 0x0080_0000 || ix >> 31 != 0 {
        if ix << 1 == 0 || ix >> 31 != 0 {
            return None;
        }
        k -= 25;
        x *= p2f(25);
        ix = x.to_bits();
    } else if ix >= 0x7f80_0000 {
        return Some(x);
    } else if ix == 0x3f80_0000 {
        return Some(0.0);
    }
    ix = ix.wrapping_add(0x3f80_0000 - 0x3f35_04f3);
    k += (ix >> 23) as i32 - 0x7f;
    ix = (ix & 0x007f_ffff) + 0x3f35_04f3;
    x = f32::from_bits(ix);
    let f = x - 1.0;
    let s = f / (2.0 + f);
    let z = s * s;
    let w = z * z;
    let t1 = w * mlaf(w, LG4, LG2);
    let t2 = z * mlaf(w, LG3, LG1);
    let r = t2 + t1;
    let hfsq = 0.5 * f * f;
    let hi = f - hfsq;
    let hi = f32::from_bits(hi.to_bits() & 0xffff_f000);
    let lo = mlaf(s, hfsq + r, f - hi - hfsq);
    let dk = k as f32;
    let l1 = mlaf(dk, LOG10_2LO, (lo + hi) * IVLN10LO);
    let l2 = mlaf(lo, IVLN10HI, l1);
    let l3 = mlaf(hi, IVLN10HI, l2);
    Some(mlaf(dk, LOG10_2HI, l3))
}

/// powf.c `log2_inline`: log2(x) * 2^5 in double.
fn powf_log2(ix: u32) -> f64 {
    let tmp = ix.wrapping_sub(0x3f33_0000);
    let i = ((tmp >> (23 - 4)) % 16) as usize;
    let top = tmp & 0xff80_0000;
    let iz = ix.wrapping_sub(top);
    let k = (top as i32) >> (23 - 5);
    let invc = POWF_TAB[2 * i];
    let logc = POWF_TAB[2 * i + 1];
    let z = f64::from(f32::from_bits(iz));
    let r = mla(z, invc, -1.0);
    let y0 = logc + f64::from(k);
    let r2 = r * r;
    let a = &POWF_POLY;
    let y = mla(a[0], r, a[1]);
    let p = mla(a[2], r, a[3]);
    let r4 = r2 * r2;
    let q = mla(a[4], r, y0);
    let q = mla(p, r2, q);
    mla(y, r4, q)
}

fn checkintf(iy: u32) -> i32 {
    let e = (iy >> 23 & 0xff) as i32;
    if e < 0x7f {
        return 0;
    }
    if e > 0x7f + 23 {
        return 2;
    }
    if iy & ((1u32 << (0x7f + 23 - e)) - 1) != 0 {
        return 0;
    }
    if iy & (1u32 << (0x7f + 23 - e)) != 0 {
        return 1;
    }
    2
}

fn zeroinfnanf(ix: u32) -> bool {
    (ix << 1).wrapping_sub(1) >= 2 * 0x7f80_0000 - 1
}

/// `powf(x, y)` (powf.c).
pub(super) fn powf(x: f32, y: f32) -> Option<f32> {
    if x.is_nan() || y.is_nan() {
        return None;
    }
    let mut sign_bias = 0u64;
    let mut ix = x.to_bits();
    let iy = y.to_bits();
    if ix.wrapping_sub(0x0080_0000) >= 0x7f80_0000 - 0x0080_0000 || zeroinfnanf(iy) {
        if zeroinfnanf(iy) {
            if iy << 1 == 0 || ix == 0x3f80_0000 || ix << 1 == 0x3f80_0000 << 1 {
                return Some(1.0);
            }
            if (ix << 1 < 0x3f80_0000 << 1) == (iy & 0x8000_0000 == 0) {
                return Some(0.0);
            }
            return Some(y * y);
        }
        if zeroinfnanf(ix) {
            let mut x2 = x * x;
            if ix & 0x8000_0000 != 0 && checkintf(iy) == 1 {
                x2 = -x2;
            }
            if iy & 0x8000_0000 != 0 && x2 == 0.0 {
                return None;
            }
            return Some(if iy & 0x8000_0000 != 0 { 1.0 / x2 } else { x2 });
        }
        if ix & 0x8000_0000 != 0 {
            match checkintf(iy) {
                0 => return None,
                1 => sign_bias = 1 << (5 + 11),
                _ => {}
            }
            ix &= 0x7fff_ffff;
        }
        if ix < 0x0080_0000 {
            ix = (x * p2f(23)).to_bits();
            ix &= 0x7fff_ffff;
            ix = ix.wrapping_sub(23 << 23);
        }
    }
    let logx = powf_log2(ix);
    let ylogx = f64::from(y) * logx;
    if (ylogx.to_bits() >> 47 & 0xffff) >= (126.0f64 * 32.0).to_bits() >> 47
        && (ylogx > f64::from_bits(0x405f_ffff_ffd1_d571) * 32.0 || ylogx <= -150.0 * 32.0)
    {
        return None;
    }
    let kd = round_bits(ylogx);
    let ki = kd as i64 as u64;
    Some(exp2f_eval(ylogx - kd, ki, sign_bias, &EXP2F_POLY_SCALED))
}
