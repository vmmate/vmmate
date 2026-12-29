// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! expm1-based hyperbolics (sinh, cosh, tanh), cbrt, hypot, fmod, sqrt and the exact rounding
//! functions, `double` and `float`: Wine 11's libs/musl/src/math (expm1.c, __expo2.c, sinh.c,
//! cosh.c, tanh.c, cbrt.c, hypot.c, fmod.c and the f forms; notices in [`super`]) and
//! dlls/msvcrt/math.c (`sqrt_validate`).

#![allow(
    clippy::excessive_precision,
    clippy::approx_constant,
    reason = "the C sources' literals, as written"
)]

use super::explog::{exp, expf};
use super::{fl, mla, mlaf, p2, p2f, round_bits, trunc_bits, trunc_bitsf};

/// `expm1(x)` (expm1.c); overflow and the large negative arguments call `math_error`.
fn expm1(mut x: f64) -> Option<f64> {
    const O_THRESHOLD: f64 = 7.09782712893383973096e+02;
    const LN2_HI: f64 = 6.93147180369123816490e-01;
    const LN2_LO: f64 = 1.90821492927058770002e-10;
    const INVLN2: f64 = 1.44269504088896338700e+00;
    const Q: [f64; 5] = [
        -3.33333333333331316428e-02,
        1.58730158725481460165e-03,
        -7.93650757867487942473e-05,
        4.00821782732936239552e-06,
        -2.01099218183624371326e-07,
    ];
    let u = x.to_bits();
    let hx = (u >> 32) as u32 & 0x7fff_ffff;
    let sign = u >> 63 != 0;
    if hx >= 0x4043_687A {
        if x.is_nan() {
            return Some(x);
        }
        if x.is_infinite() {
            return Some(if sign { -1.0 } else { x });
        }
        if sign || x > O_THRESHOLD {
            return None;
        }
    }
    let k: i32;
    let mut c = 0.0;
    if hx > 0x3fd6_2e42 {
        let (hi, lo);
        if hx < 0x3FF0_A2B2 {
            if !sign {
                hi = x - LN2_HI;
                lo = LN2_LO;
                k = 1;
            } else {
                hi = x + LN2_HI;
                lo = -LN2_LO;
                k = -1;
            }
        } else {
            k = mla(INVLN2, x, if sign { -0.5 } else { 0.5 }) as i32;
            let t = f64::from(k);
            hi = mla(-t, LN2_HI, x);
            lo = t * LN2_LO;
        }
        x = hi - lo;
        c = (hi - x) - lo;
    } else if hx < 0x3c90_0000 {
        return Some(x);
    } else {
        k = 0;
    }
    let hfx = 0.5 * x;
    let hxs = x * hfx;
    let r1 = mla(
        hxs,
        mla(
            hxs,
            mla(hxs, mla(hxs, mla(hxs, Q[4], Q[3]), Q[2]), Q[1]),
            Q[0],
        ),
        1.0,
    );
    let t = mla(-r1, hfx, 3.0);
    let mut e = hxs * ((r1 - t) / mla(-x, t, 6.0));
    if k == 0 {
        return Some(x - mla(x, e, -hxs));
    }
    e = mla(x, e - c, -c);
    e -= hxs;
    if k == -1 {
        return Some(mla(0.5, x - e, -0.5));
    }
    if k == 1 {
        if x < -0.25 {
            return Some(-2.0 * (e - (x + 0.5)));
        }
        return Some(mla(2.0, x - e, 1.0));
    }
    let twopk = f64::from_bits(((0x3ff + k) as u64) << 52);
    if !(0..=56).contains(&k) {
        let mut y = x - e + 1.0;
        if k == 1024 {
            y = y * 2.0 * p2(1023);
        } else {
            y *= twopk;
        }
        return Some(y - 1.0);
    }
    let uf = f64::from_bits(((0x3ff - k) as u64) << 52);
    Some(if k < 20 {
        (x - e + (1.0 - uf)) * twopk
    } else {
        (x - (e + uf) + 1.0) * twopk
    })
}

/// `__expo2`: exp(x) * sign for the arguments where exp(x) alone overflows; the inner `exp`
/// still calls `math_error` past exp's own range.
fn expo2(x: f64, sign: f64) -> Option<f64> {
    const K: u32 = 2043;
    const KLN2: f64 = f64::from_bits(0x4096_2066_151a_dd8b);
    let scale = f64::from_bits(u64::from((0x3ff + K / 2) << 20) << 32);
    Some(exp(x - KLN2)? * (sign * scale) * scale)
}

/// `sinh(x)` (sinh.c).
pub(super) fn sinh(x: f64) -> Option<f64> {
    if x.is_nan() {
        return None;
    }
    let h = if x.to_bits() >> 63 != 0 { -0.5 } else { 0.5 };
    let absx = x.abs();
    let w = (absx.to_bits() >> 32) as u32;
    if w < 0x4086_2e42 {
        let t = expm1(absx)?;
        if w < 0x3ff0_0000 {
            if w < 0x3ff0_0000 - (26 << 20) {
                return Some(x);
            }
            return Some(h * mla(2.0, t, -(t * t / (t + 1.0))));
        }
        return Some(h * (t + t / (t + 1.0)));
    }
    expo2(absx, 2.0 * h)
}

/// `cosh(x)` (cosh.c).
pub(super) fn cosh(x: f64) -> Option<f64> {
    if x.is_nan() {
        return None;
    }
    let x = x.abs();
    let w = (x.to_bits() >> 32) as u32;
    if w < 0x3fe6_2e42 {
        if w < 0x3ff0_0000 - (26 << 20) {
            return Some(1.0);
        }
        let t = expm1(x)?;
        return Some(1.0 + t * t / (2.0 * (1.0 + t)));
    }
    if w < 0x4086_2e42 {
        let t = exp(x)?;
        return Some(0.5 * (t + 1.0 / t));
    }
    expo2(x, 1.0)
}

/// `tanh(x)` (tanh.c; msvcrt's NaN report is declined with every NaN).
pub(super) fn tanh(x: f64) -> Option<f64> {
    if x.is_nan() {
        return None;
    }
    let sign = x.to_bits() >> 63 != 0;
    let x = x.abs();
    let w = (x.to_bits() >> 32) as u32;
    let t = if w > 0x3fe1_93ea {
        if w > 0x4034_0000 {
            1.0 - 0.0 / x
        } else {
            let t = expm1(2.0 * x)?;
            1.0 - 2.0 / (t + 2.0)
        }
    } else if w > 0x3fd0_58ae {
        let t = expm1(2.0 * x)?;
        t / (t + 2.0)
    } else if w >= 0x0010_0000 {
        let t = expm1(-2.0 * x)?;
        -t / (t + 2.0)
    } else {
        x
    };
    Some(if sign { -t } else { t })
}

/// `expm1f(x)` (expm1f.c).
fn expm1f(mut x: f32) -> Option<f32> {
    const LN2_HI: f32 = fl(6.9313812256e-01);
    const LN2_LO: f32 = fl(9.0580006145e-06);
    const INVLN2: f32 = fl(1.4426950216e+00);
    const Q1: f32 = fl(-3.3333212137e-2);
    const Q2: f32 = fl(1.5807170421e-3);
    let u = x.to_bits();
    let hx = u & 0x7fff_ffff;
    let sign = u >> 31 != 0;
    if hx >= 0x4195_b844 {
        if hx > 0x7f80_0000 {
            return Some(x);
        }
        if sign || hx > 0x42b1_7217 {
            return None;
        }
    }
    let k: i32;
    let mut c = 0.0;
    if hx > 0x3eb1_7218 {
        let (hi, lo);
        if hx < 0x3F85_1592 {
            if !sign {
                hi = x - LN2_HI;
                lo = LN2_LO;
                k = 1;
            } else {
                hi = x + LN2_HI;
                lo = -LN2_LO;
                k = -1;
            }
        } else {
            k = mlaf(INVLN2, x, if sign { -0.5 } else { 0.5 }) as i32;
            let t = k as f32;
            hi = mlaf(-t, LN2_HI, x);
            lo = t * LN2_LO;
        }
        x = hi - lo;
        c = (hi - x) - lo;
    } else if hx < 0x3300_0000 {
        return Some(x);
    } else {
        k = 0;
    }
    let hfx = 0.5 * x;
    let hxs = x * hfx;
    let r1 = mlaf(hxs, mlaf(hxs, Q2, Q1), 1.0);
    let t = mlaf(-r1, hfx, 3.0);
    let mut e = hxs * ((r1 - t) / mlaf(-x, t, 6.0));
    if k == 0 {
        return Some(x - mlaf(x, e, -hxs));
    }
    e = mlaf(x, e - c, -c);
    e -= hxs;
    if k == -1 {
        return Some(mlaf(0.5, x - e, -0.5));
    }
    if k == 1 {
        if x < -0.25 {
            return Some(-2.0 * (e - (x + 0.5)));
        }
        return Some(mlaf(2.0, x - e, 1.0));
    }
    let twopk = f32::from_bits(((0x7f + k) as u32) << 23);
    if !(0..=56).contains(&k) {
        let mut y = x - e + 1.0;
        if k == 128 {
            y = y * 2.0 * p2f(127);
        } else {
            y *= twopk;
        }
        return Some(y - 1.0);
    }
    let uf = f32::from_bits(((0x7f - k) as u32) << 23);
    Some(if k < 23 {
        (x - e + (1.0 - uf)) * twopk
    } else {
        (x - (e + uf) + 1.0) * twopk
    })
}

fn expo2f(x: f32, sign: f32) -> Option<f32> {
    const K: u32 = 235;
    const KLN2: f32 = f32::from_bits(0x4322_e3bc);
    let scale = f32::from_bits((0x7f + K / 2) << 23);
    Some(expf(x - KLN2)? * (sign * scale) * scale)
}

/// `sinhf(x)` (sinhf.c).
pub(super) fn sinhf(x: f32) -> Option<f32> {
    if x.is_nan() {
        return None;
    }
    let h: f32 = if x.to_bits() >> 31 != 0 { -0.5 } else { 0.5 };
    let absx = x.abs();
    let w = absx.to_bits();
    if w < 0x42b1_7217 {
        let t = expm1f(absx)?;
        if w < 0x3f80_0000 {
            if w < 0x3f80_0000 - (12 << 23) {
                return Some(x);
            }
            return Some(h * mlaf(2.0, t, -(t * t / (t + 1.0))));
        }
        return Some(h * (t + t / (t + 1.0)));
    }
    expo2f(absx, 2.0 * h)
}

/// `coshf(x)` (coshf.c).
pub(super) fn coshf(x: f32) -> Option<f32> {
    if x.is_nan() {
        return None;
    }
    let x = x.abs();
    let w = x.to_bits();
    if w < 0x3f31_7217 {
        if w < 0x3f80_0000 - (12 << 23) {
            return Some(1.0);
        }
        let t = expm1f(x)?;
        return Some(1.0 + t * t / (2.0 * (1.0 + t)));
    }
    if w < 0x42b1_7217 {
        let t = expf(x)?;
        return Some(0.5 * (t + 1.0 / t));
    }
    expo2f(x, 1.0)
}

/// `tanhf(x)` (tanhf.c).
pub(super) fn tanhf(x: f32) -> Option<f32> {
    if x.is_nan() {
        return None;
    }
    let sign = x.to_bits() >> 31 != 0;
    let x = x.abs();
    let w = x.to_bits();
    let t = if w > 0x3f0c_9f54 {
        if w > 0x4120_0000 {
            1.0 + 0.0 / x
        } else {
            let t = expm1f(2.0 * x)?;
            1.0 - 2.0 / (t + 2.0)
        }
    } else if w > 0x3e82_c578 {
        let t = expm1f(2.0 * x)?;
        t / (t + 2.0)
    } else if w >= 0x0080_0000 {
        let t = expm1f(-2.0 * x)?;
        -t / (t + 2.0)
    } else {
        x
    };
    Some(if sign { -t } else { t })
}

/// `cbrt(x)` (cbrt.c).
pub(super) fn cbrt(x: f64) -> Option<f64> {
    const B1: u32 = 715094163;
    const B2: u32 = 696219795;
    const P0: f64 = 1.87595182427177009643;
    const P1: f64 = -1.88497979543377169875;
    const P2: f64 = 1.621429720105354466140;
    const P3: f64 = -0.758397934778766047437;
    const P4: f64 = 0.145996192886612446982;
    if x.is_nan() {
        return None;
    }
    let mut u = x.to_bits();
    let mut hx = (u >> 32) as u32 & 0x7fff_ffff;
    if hx >= 0x7ff0_0000 {
        return Some(x + x);
    }
    if hx < 0x0010_0000 {
        u = (x * p2(54)).to_bits();
        hx = (u >> 32) as u32 & 0x7fff_ffff;
        if hx == 0 {
            return Some(x);
        }
        hx = hx / 3 + B2;
    } else {
        hx = hx / 3 + B1;
    }
    u &= 1u64 << 63;
    u |= u64::from(hx) << 32;
    let mut t = f64::from_bits(u);
    let r = (t * t) * (t / x);
    t *= mla((r * r) * r, mla(r, P4, P3), mla(r, mla(r, P2, P1), P0));
    t = f64::from_bits(t.to_bits().wrapping_add(0x8000_0000) & 0xffff_ffff_c000_0000);
    let s = t * t;
    let r = x / s;
    let w = t + t;
    let r = (r - t) / (w + r);
    Some(mla(t, r, t))
}

/// `cbrtf(x)` (cbrtf.c).
pub(super) fn cbrtf(x: f32) -> Option<f32> {
    const B1: u32 = 709958130;
    const B2: u32 = 642849266;
    if x.is_nan() {
        return None;
    }
    let mut u = x.to_bits();
    let mut hx = u & 0x7fff_ffff;
    if hx >= 0x7f80_0000 {
        return Some(x + x);
    }
    if hx < 0x0080_0000 {
        if hx == 0 {
            return Some(x);
        }
        u = (x * p2f(24)).to_bits();
        hx = u & 0x7fff_ffff;
        hx = hx / 3 + B2;
    } else {
        hx = hx / 3 + B1;
    }
    u &= 0x8000_0000;
    u |= hx;
    let xd = f64::from(x);
    let mut t = f64::from(f32::from_bits(u));
    let r = t * t * t;
    t = t * (xd + xd + r) / (xd + r + r);
    let r = t * t * t;
    t = t * (xd + xd + r) / (xd + r + r);
    Some(t as f32)
}

/// `hypot.c` `sq`: x*x as hi + lo exactly.
fn sq(x: f64) -> (f64, f64) {
    let xc = x * (p2(27) + 1.0);
    let xh = x - xc + xc;
    let xl = x - xh;
    let hi = x * x;
    (hi, mla(xl, xl, mla(2.0 * xh, xl, mla(xh, xh, -hi))))
}

/// `_hypot(x, y)` (hypot.c; ucrtbase's `hypot` is the same function).
pub(super) fn hypot(x: f64, y: f64) -> Option<f64> {
    if x.is_nan() || y.is_nan() {
        return None;
    }
    let mut ux = x.to_bits() & u64::MAX >> 1;
    let mut uy = y.to_bits() & u64::MAX >> 1;
    if ux < uy {
        core::mem::swap(&mut ux, &mut uy);
    }
    let ex = (ux >> 52) as i32;
    let ey = (uy >> 52) as i32;
    let mut x = f64::from_bits(ux);
    let mut y = f64::from_bits(uy);
    if ey == 0x7ff {
        return Some(y);
    }
    if ex == 0x7ff || uy == 0 {
        return Some(x);
    }
    if ex - ey > 64 {
        return Some(x + y);
    }
    let mut z = 1.0;
    if ex > 0x3ff + 510 {
        z = p2(700);
        x *= p2(-700);
        y *= p2(-700);
    } else if ey < 0x3ff - 450 {
        z = p2(-700);
        x *= p2(700);
        y *= p2(700);
    }
    let (hx, lx) = sq(x);
    let (hy, ly) = sq(y);
    Some(z * (ly + lx + hy + hx).sqrt())
}

/// `_hypotf(x, y)` (hypotf.c): the sum is rounded to `float` before `sqrtf`, as Wine's C does.
pub(super) fn hypotf(x: f32, y: f32) -> Option<f32> {
    if x.is_nan() || y.is_nan() {
        return None;
    }
    let mut ux = x.to_bits() & u32::MAX >> 1;
    let mut uy = y.to_bits() & u32::MAX >> 1;
    if ux < uy {
        core::mem::swap(&mut ux, &mut uy);
    }
    let mut x = f32::from_bits(ux);
    let mut y = f32::from_bits(uy);
    if uy == 0xff << 23 {
        return Some(y);
    }
    if ux >= 0xff << 23 || uy == 0 || ux - uy >= 25 << 23 {
        return Some(x + y);
    }
    let mut z = 1.0f32;
    if ux >= (0x7f + 60) << 23 {
        z = p2f(90);
        x *= p2f(-90);
        y *= p2f(-90);
    } else if uy < (0x7f - 60) << 23 {
        z = p2f(-90);
        x *= p2f(90);
        y *= p2f(90);
    }
    let (xd, yd) = (f64::from(x), f64::from(y));
    Some(z * (mla(xd, xd, yd * yd) as f32).sqrt())
}

/// `fmod(x, y)` (fmod.c, exact). An infinite x calls `math_error`; y == 0 is declined.
pub(super) fn fmod(x: f64, y: f64) -> Option<f64> {
    if x.is_nan() || y.is_nan() || x.is_infinite() || y == 0.0 {
        return None;
    }
    let mut uxi = x.to_bits();
    let mut uyi = y.to_bits();
    let mut ex = (uxi >> 52 & 0x7ff) as i32;
    let mut ey = (uyi >> 52 & 0x7ff) as i32;
    let sx = uxi >> 63;
    if uxi << 1 <= uyi << 1 {
        if uxi << 1 == uyi << 1 {
            return Some(0.0 * x);
        }
        return Some(x);
    }
    if ex == 0 {
        let mut i = uxi << 12;
        while i >> 63 == 0 {
            ex -= 1;
            i <<= 1;
        }
        uxi <<= -ex + 1;
    } else {
        uxi &= u64::MAX >> 12;
        uxi |= 1u64 << 52;
    }
    if ey == 0 {
        let mut i = uyi << 12;
        while i >> 63 == 0 {
            ey -= 1;
            i <<= 1;
        }
        uyi <<= -ey + 1;
    } else {
        uyi &= u64::MAX >> 12;
        uyi |= 1u64 << 52;
    }
    while ex > ey {
        let i = uxi.wrapping_sub(uyi);
        if i >> 63 == 0 {
            if i == 0 {
                return Some(0.0 * x);
            }
            uxi = i;
        }
        uxi <<= 1;
        ex -= 1;
    }
    let i = uxi.wrapping_sub(uyi);
    if i >> 63 == 0 {
        if i == 0 {
            return Some(0.0 * x);
        }
        uxi = i;
    }
    while uxi >> 52 == 0 {
        uxi <<= 1;
        ex -= 1;
    }
    if ex > 0 {
        uxi -= 1u64 << 52;
        uxi |= (ex as u64) << 52;
    } else {
        uxi >>= -ex + 1;
    }
    uxi |= sx << 63;
    Some(f64::from_bits(uxi))
}

/// `fmodf(x, y)` (fmodf.c).
pub(super) fn fmodf(x: f32, y: f32) -> Option<f32> {
    if x.is_nan() || y.is_nan() || x.is_infinite() || y == 0.0 {
        return None;
    }
    let mut uxi = x.to_bits();
    let mut uyi = y.to_bits();
    let mut ex = (uxi >> 23 & 0xff) as i32;
    let mut ey = (uyi >> 23 & 0xff) as i32;
    let sx = uxi & 0x8000_0000;
    if uxi << 1 <= uyi << 1 {
        if uxi << 1 == uyi << 1 {
            return Some(0.0 * x);
        }
        return Some(x);
    }
    if ex == 0 {
        let mut i = uxi << 9;
        while i >> 31 == 0 {
            ex -= 1;
            i <<= 1;
        }
        uxi <<= -ex + 1;
    } else {
        uxi &= u32::MAX >> 9;
        uxi |= 1u32 << 23;
    }
    if ey == 0 {
        let mut i = uyi << 9;
        while i >> 31 == 0 {
            ey -= 1;
            i <<= 1;
        }
        uyi <<= -ey + 1;
    } else {
        uyi &= u32::MAX >> 9;
        uyi |= 1u32 << 23;
    }
    while ex > ey {
        let i = uxi.wrapping_sub(uyi);
        if i >> 31 == 0 {
            if i == 0 {
                return Some(0.0 * x);
            }
            uxi = i;
        }
        uxi <<= 1;
        ex -= 1;
    }
    let i = uxi.wrapping_sub(uyi);
    if i >> 31 == 0 {
        if i == 0 {
            return Some(0.0 * x);
        }
        uxi = i;
    }
    while uxi >> 23 == 0 {
        uxi <<= 1;
        ex -= 1;
    }
    if ex > 0 {
        uxi -= 1u32 << 23;
        uxi |= (ex as u32) << 23;
    } else {
        uxi >>= -ex + 1;
    }
    uxi |= sx;
    Some(f32::from_bits(uxi))
}

/// `sqrt(x)` (Wine's `MSVCRT_sqrt`): a negative x calls `math_error`, a NaN gets its quiet bit set
/// (both declined); everything else is the exact hardware square root.
pub(super) fn sqrt(x: f64) -> Option<f64> {
    if x.is_nan() || x < 0.0 {
        return None;
    }
    Some(x.sqrt())
}

/// `sqrtf(x)` (Wine's `MSVCRT_sqrtf`).
pub(super) fn sqrtf(x: f32) -> Option<f32> {
    if x.is_nan() || x < 0.0 {
        return None;
    }
    Some(x.sqrt())
}

/// `floor(x)`, exact.
pub(super) fn floor(x: f64) -> Option<f64> {
    if x.is_nan() {
        return None;
    }
    let t = trunc_bits(x);
    Some(if x < 0.0 && t != x { t - 1.0 } else { t })
}

/// `ceil(x)`, exact.
pub(super) fn ceil(x: f64) -> Option<f64> {
    if x.is_nan() {
        return None;
    }
    let t = trunc_bits(x);
    Some(if x > 0.0 && t != x { t + 1.0 } else { t })
}

/// `trunc(x)`, exact.
pub(super) fn trunc(x: f64) -> Option<f64> {
    if x.is_nan() {
        return None;
    }
    Some(trunc_bits(x))
}

/// `round(x)`: half away from zero, exact.
pub(super) fn round(x: f64) -> Option<f64> {
    if x.is_nan() {
        return None;
    }
    Some(round_bits(x))
}

/// `floorf(x)`, exact.
pub(super) fn floorf(x: f32) -> Option<f32> {
    if x.is_nan() {
        return None;
    }
    let t = trunc_bitsf(x);
    Some(if x < 0.0 && t != x { t - 1.0 } else { t })
}

/// `ceilf(x)`, exact.
pub(super) fn ceilf(x: f32) -> Option<f32> {
    if x.is_nan() {
        return None;
    }
    let t = trunc_bitsf(x);
    Some(if x > 0.0 && t != x { t + 1.0 } else { t })
}

/// `truncf(x)`, exact.
pub(super) fn truncf(x: f32) -> Option<f32> {
    if x.is_nan() {
        return None;
    }
    Some(trunc_bitsf(x))
}

/// `roundf(x)`: half away from zero, exact.
pub(super) fn roundf(x: f32) -> Option<f32> {
    if x.is_nan() {
        return None;
    }
    let mut u = x.to_bits();
    let e = (u >> 23 & 0xff) as i32 - 0x7f;
    if e >= 23 {
        return Some(x);
    }
    if e < -1 {
        return Some(0.0 * x);
    }
    if e == -1 {
        return Some(if u >> 31 != 0 { -1.0 } else { 1.0 });
    }
    let tmp = 0x007f_ffffu32 >> e;
    if u & tmp == 0 {
        return Some(x);
    }
    u += 0x0040_0000u32 >> e;
    u &= !tmp;
    Some(f32::from_bits(u))
}
