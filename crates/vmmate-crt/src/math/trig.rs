// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! sin, cos, tan, asin, acos, atan, atan2 and their `float` forms: Wine 11's libs/musl/src/math
//! (fdlibm: __rem_pio2.c, __rem_pio2_large.c, __sin.c, __cos.c, __tan.c, __rem_pio2f.c,
//! __sindf.c, __cosdf.c, __tandf.c and the callers; notices in [`super`]).

#![allow(
    clippy::excessive_precision,
    clippy::approx_constant,
    reason = "the C sources' literals, as written"
)]

use super::{
    barrier, fl, hi_word, lo_word, mla, mlaf, p2, p2f, rint, scalbn, trunc_bits, with_lo_word,
};

const INIT_JK: [usize; 4] = [3, 4, 4, 6];

/// 2/pi in 24-bit chunks (the first 66: Windows' long double is a double, so Wine's build
/// stops there).
const IPIO2: [i32; 66] = [
    0xA2F983, 0x6E4E44, 0x1529FC, 0x2757D1, 0xF534DD, 0xC0DB62, 0x95993C, 0x439041, 0xFE5163,
    0xABDEBB, 0xC561B7, 0x246E3A, 0x424DD2, 0xE00649, 0x2EEA09, 0xD1921C, 0xFE1DEB, 0x1CB129,
    0xA73EE8, 0x8235F5, 0x2EBB44, 0x84E99C, 0x7026B4, 0x5F7E41, 0x3991D6, 0x398353, 0x39F49C,
    0x845F8B, 0xBDF928, 0x3B1FF8, 0x97FFDE, 0x05980F, 0xEF2F11, 0x8B5A0A, 0x6D1F6D, 0x367ECF,
    0x27CB09, 0xB74F46, 0x3F669E, 0x5FEA2D, 0x7527BA, 0xC7EBE5, 0xF17B3D, 0x0739F7, 0x8A5292,
    0xEA6BFB, 0x5FB11F, 0x8D5D08, 0x560330, 0x46FC7B, 0x6BABF0, 0xCFBC20, 0x9AF436, 0x1DA9E3,
    0x91615E, 0xE61B08, 0x659985, 0x5F14A0, 0x68408D, 0xFFD880, 0x4D7327, 0x310606, 0x1556CA,
    0x73A8C9, 0x60E27B, 0xC08C6B,
];

const PIO2: [f64; 8] = [
    1.57079625129699707031e+00,
    7.54978941586159635335e-08,
    5.39030252995776476554e-15,
    3.28200341580791294123e-22,
    1.27065575308067607349e-29,
    1.22933308981111328932e-36,
    2.73370053816464559624e-44,
    2.16741683877804819444e-51,
];

/// `floor` for the reduction's finite values.
fn floor(x: f64) -> f64 {
    let t = trunc_bits(x);
    if x < 0.0 && t != x { t - 1.0 } else { t }
}

/// `__rem_pio2_large` for prec 0 (one double out) and 1 (two), returning n mod 8.
#[allow(
    clippy::needless_range_loop,
    reason = "the fdlibm index arithmetic, as written"
)]
fn rem_pio2_large(x: &[f64], y: &mut [f64; 2], e0: i32, nx: usize, prec: usize) -> i32 {
    let jk = INIT_JK[prec];
    let jp = jk;
    let jx = nx - 1;
    let jv = ((e0 - 3) / 24).max(0) as usize;
    let mut q0 = e0 - 24 * (jv as i32 + 1);
    let mut iq = [0i32; 20];
    let mut f = [0f64; 20];
    let mut fq = [0f64; 20];
    let mut q = [0f64; 20];
    for (i, fi) in f.iter_mut().enumerate().take(jx + jk + 1) {
        let j = (jv + i) as isize - jx as isize;
        *fi = if j < 0 {
            0.0
        } else {
            f64::from(IPIO2[j as usize])
        };
    }
    for i in 0..=jk {
        let mut fw = 0.0;
        for j in 0..=jx {
            fw = mla(x[j], f[jx + i - j], fw);
        }
        q[i] = fw;
    }
    let mut jz = jk;
    let (mut n, mut ih, mut z);
    loop {
        let mut i = 0;
        let mut j = jz;
        z = q[jz];
        while j > 0 {
            let fw = f64::from((p2(-24) * z) as i32);
            iq[i] = mla(-p2(24), fw, z) as i32;
            z = q[j - 1] + fw;
            i += 1;
            j -= 1;
        }
        z = scalbn(z, q0);
        z = mla(-8.0, floor(z * 0.125), z);
        n = z as i32;
        z -= f64::from(n);
        ih = 0;
        if q0 > 0 {
            let i = iq[jz - 1] >> (24 - q0);
            n += i;
            iq[jz - 1] -= i << (24 - q0);
            ih = iq[jz - 1] >> (23 - q0);
        } else if q0 == 0 {
            ih = iq[jz - 1] >> 23;
        } else if z >= 0.5 {
            ih = 2;
        }
        if ih > 0 {
            n += 1;
            let mut carry = 0;
            for i in 0..jz {
                let j = iq[i];
                if carry == 0 {
                    if j != 0 {
                        carry = 1;
                        iq[i] = 0x100_0000 - j;
                    }
                } else {
                    iq[i] = 0xff_ffff - j;
                }
            }
            if q0 > 0 {
                match q0 {
                    1 => iq[jz - 1] &= 0x7f_ffff,
                    2 => iq[jz - 1] &= 0x3f_ffff,
                    _ => {}
                }
            }
            if ih == 2 {
                z = 1.0 - z;
                if carry != 0 {
                    z -= scalbn(1.0, q0);
                }
            }
        }
        if z == 0.0 {
            let mut j = 0;
            for i in (jk..jz).rev() {
                j |= iq[i];
            }
            if j == 0 {
                let mut k = 1;
                while iq[jk - k] == 0 {
                    k += 1;
                }
                for i in jz + 1..=jz + k {
                    f[jx + i] = f64::from(IPIO2[jv + i]);
                    let mut fw = 0.0;
                    for j in 0..=jx {
                        fw = mla(x[j], f[jx + i - j], fw);
                    }
                    q[i] = fw;
                }
                jz += k;
                continue;
            }
        }
        break;
    }
    if z == 0.0 {
        jz -= 1;
        q0 -= 24;
        while iq[jz] == 0 {
            jz -= 1;
            q0 -= 24;
        }
    } else {
        z = scalbn(z, -q0);
        if z >= p2(24) {
            let fw = f64::from((p2(-24) * z) as i32);
            iq[jz] = mla(-p2(24), fw, z) as i32;
            jz += 1;
            q0 += 24;
            iq[jz] = fw as i32;
        } else {
            iq[jz] = z as i32;
        }
    }
    let mut fw = scalbn(1.0, q0);
    for i in (0..=jz).rev() {
        q[i] = fw * f64::from(iq[i]);
        fw *= p2(-24);
    }
    for i in (0..=jz).rev() {
        let mut fw = 0.0;
        let mut k = 0;
        while k <= jp && k <= jz - i {
            fw = mla(PIO2[k], q[i + k], fw);
            k += 1;
        }
        fq[jz - i] = fw;
    }
    let mut fw = 0.0;
    for i in (0..=jz).rev() {
        fw += fq[i];
    }
    y[0] = if ih == 0 { fw } else { -fw };
    if prec > 0 {
        fw = fq[0] - fw;
        for i in 1..=jz {
            fw += fq[i];
        }
        y[1] = if ih == 0 { fw } else { -fw };
    }
    n & 7
}

/// `__rem_pio2`: x - n*pi/2 as y[0] + y[1], returning n.
fn rem_pio2(x: f64, y: &mut [f64; 2]) -> i32 {
    const PIO4: f64 = f64::from_bits(0x3fe9_21fb_5444_2d18);
    const INVPIO2: f64 = 6.36619772367581382433e-01;
    const PIO2_1: f64 = 1.57079632673412561417e+00;
    const PIO2_1T: f64 = 6.07710050650619224932e-11;
    const PIO2_2: f64 = 6.07710050630396597660e-11;
    const PIO2_2T: f64 = 2.02226624879595063154e-21;
    const PIO2_3: f64 = 2.02226624871116645580e-21;
    const PIO2_3T: f64 = 8.47842766036889956997e-32;
    let u = x.to_bits();
    let sign = u >> 63 != 0;
    let ix = (u >> 32) as u32 & 0x7fff_ffff;
    let small = |k: f64, n: i32, y: &mut [f64; 2]| -> i32 {
        if !sign {
            let z = x - k * PIO2_1;
            y[0] = z - k * PIO2_1T;
            y[1] = (z - y[0]) - k * PIO2_1T;
            n
        } else {
            let z = x + k * PIO2_1;
            y[0] = z + k * PIO2_1T;
            y[1] = (z - y[0]) + k * PIO2_1T;
            -n
        }
    };
    let medium = ix <= 0x400f_6a7a && ix & 0xfffff == 0x921fb
        || ix > 0x400f_6a7a && ix <= 0x4015_fdbc && ix == 0x4012_d97c
        || ix > 0x4015_fdbc && ix <= 0x401c_463b && ix == 0x4019_21fb
        || ix > 0x401c_463b && ix < 0x4139_21fb;
    if !medium {
        if ix <= 0x400f_6a7a {
            return if ix <= 0x4002_d97c {
                small(1.0, 1, y)
            } else {
                small(2.0, 2, y)
            };
        }
        if ix <= 0x401c_463b {
            return if ix <= 0x4015_fdbc {
                small(3.0, 3, y)
            } else {
                small(4.0, 4, y)
            };
        }
    }
    if medium {
        let mut fn_ = rint(x * INVPIO2);
        let mut n = fn_ as i32;
        let mut r = mla(-fn_, PIO2_1, x);
        let mut w = fn_ * PIO2_1T;
        if r - w < -PIO4 {
            n -= 1;
            fn_ -= 1.0;
            r = mla(-fn_, PIO2_1, x);
            w = fn_ * PIO2_1T;
        } else if r - w > PIO4 {
            n += 1;
            fn_ += 1.0;
            r = mla(-fn_, PIO2_1, x);
            w = fn_ * PIO2_1T;
        }
        y[0] = r - w;
        let ey = (y[0].to_bits() >> 52 & 0x7ff) as i32;
        let ex = (ix >> 20) as i32;
        if ex - ey > 16 {
            let t = r;
            w = fn_ * PIO2_2;
            r = t - w;
            w = mla(fn_, PIO2_2T, -((t - r) - w));
            y[0] = r - w;
            let ey = (y[0].to_bits() >> 52 & 0x7ff) as i32;
            if ex - ey > 49 {
                let t = r;
                w = fn_ * PIO2_3;
                r = t - w;
                w = mla(fn_, PIO2_3T, -((t - r) - w));
                y[0] = r - w;
            }
        }
        y[1] = (r - y[0]) - w;
        return n;
    }
    let mut z = f64::from_bits((u & u64::MAX >> 12) | ((0x3ff + 23) as u64) << 52);
    let mut tx = [0f64; 3];
    for t in tx.iter_mut().take(2) {
        *t = f64::from(z as i32);
        z = (z - *t) * p2(24);
    }
    tx[2] = z;
    let mut i = 2;
    while tx[i] == 0.0 {
        i -= 1;
    }
    let mut ty = [0f64; 2];
    let n = rem_pio2_large(&tx, &mut ty, (ix >> 20) as i32 - (0x3ff + 23), i + 1, 1);
    if sign {
        y[0] = -ty[0];
        y[1] = -ty[1];
        return -n;
    }
    *y = ty;
    n
}

fn k_sin(x: f64, y: f64, iy: bool) -> f64 {
    const S1: f64 = -1.66666666666666324348e-01;
    const S2: f64 = 8.33333333332248946124e-03;
    const S3: f64 = -1.98412698298579493134e-04;
    const S4: f64 = 2.75573137070700676789e-06;
    const S5: f64 = -2.50507602534068634195e-08;
    const S6: f64 = 1.58969099521155010221e-10;
    let z = x * x;
    let w = z * z;
    let r = mla(z * w, mla(z, S6, S5), mla(z, mla(z, S4, S3), S2));
    let v = z * x;
    if !iy {
        return mla(v, mla(z, r, S1), x);
    }
    x - mla(-v, S1, mla(z, mla(0.5, y, -(v * r)), -y))
}

fn k_cos(x: f64, y: f64) -> f64 {
    const C1: f64 = 4.16666666666666019037e-02;
    const C2: f64 = -1.38888888888741095749e-03;
    const C3: f64 = 2.48015872894767294178e-05;
    const C4: f64 = -2.75573143513906633035e-07;
    const C5: f64 = 2.08757232129817482790e-09;
    const C6: f64 = -1.13596475577881948265e-11;
    let z = x * x;
    let w = z * z;
    let r = mla(
        z,
        mla(z, mla(z, C3, C2), C1),
        w * w * mla(z, mla(z, C6, C5), C4),
    );
    let hz = 0.5 * z;
    let w = 1.0 - hz;
    w + (((1.0 - w) - hz) + mla(z, r, -(x * y)))
}

fn k_tan(mut x: f64, mut y: f64, odd: bool) -> f64 {
    const T: [f64; 13] = [
        3.33333333333334091986e-01,
        1.33333333333201242699e-01,
        5.39682539762260521377e-02,
        2.18694882948595424599e-02,
        8.86323982359930005737e-03,
        3.59207910759131235356e-03,
        1.45620945432529025516e-03,
        5.88041240820264096874e-04,
        2.46463134818469906812e-04,
        7.81794442939557092300e-05,
        7.14072491382608190305e-05,
        -1.85586374855275456654e-05,
        2.59073051863633712884e-05,
    ];
    const PIO4: f64 = 7.85398163397448278999e-01;
    const PIO4LO: f64 = 3.06161699786838301793e-17;
    let hx = hi_word(x);
    let big = hx & 0x7fff_ffff >= 0x3FE5_9428;
    let sign = hx >> 31 != 0;
    if big {
        if sign {
            x = -x;
            y = -y;
        }
        x = (PIO4 - x) + (PIO4LO - y);
        y = 0.0;
    }
    let z = x * x;
    let w = z * z;
    let r = mla(
        w,
        mla(w, mla(w, mla(w, mla(w, T[11], T[9]), T[7]), T[5]), T[3]),
        T[1],
    );
    let v = z * mla(
        w,
        mla(w, mla(w, mla(w, mla(w, T[12], T[10]), T[8]), T[6]), T[4]),
        T[2],
    );
    let s = z * x;
    let r = mla(s, T[0], mla(z, mla(s, r + v, y), y));
    let w = x + r;
    if big {
        let s = f64::from(1 - 2 * i32::from(odd));
        let v = mla(-2.0, x + (r - w * w / (w + s)), s);
        return if sign { -v } else { v };
    }
    if !odd {
        return w;
    }
    let w0 = with_lo_word(w, 0);
    let v = r - (w0 - x);
    let a = -1.0 / w;
    let a0 = with_lo_word(a, 0);
    mla(a, mla(a0, v, mla(a0, w0, 1.0)), a0)
}

/// `sin(x)` (sin.c); infinity calls `math_error` (declined).
pub(super) fn sin(x: f64) -> Option<f64> {
    if !x.is_finite() {
        return None;
    }
    let ix = hi_word(x) & 0x7fff_ffff;
    if ix <= 0x3fe9_21fb {
        if ix < 0x3e50_0000 {
            return Some(x);
        }
        return Some(k_sin(x, 0.0, false));
    }
    let mut y = [0.0; 2];
    let n = rem_pio2(x, &mut y);
    Some(match n & 3 {
        0 => k_sin(y[0], y[1], true),
        1 => k_cos(y[0], y[1]),
        2 => -k_sin(y[0], y[1], true),
        _ => -k_cos(y[0], y[1]),
    })
}

/// `cos(x)` (cos.c).
pub(super) fn cos(x: f64) -> Option<f64> {
    if !x.is_finite() {
        return None;
    }
    let ix = hi_word(x) & 0x7fff_ffff;
    if ix <= 0x3fe9_21fb {
        if ix < 0x3e46_a09e {
            return Some(1.0);
        }
        return Some(k_cos(x, 0.0));
    }
    let mut y = [0.0; 2];
    let n = rem_pio2(x, &mut y);
    Some(match n & 3 {
        0 => k_cos(y[0], y[1]),
        1 => -k_sin(y[0], y[1], true),
        2 => -k_cos(y[0], y[1]),
        _ => k_sin(y[0], y[1], true),
    })
}

/// `tan(x)` (tan.c).
pub(super) fn tan(x: f64) -> Option<f64> {
    if !x.is_finite() {
        return None;
    }
    let ix = hi_word(x) & 0x7fff_ffff;
    if ix <= 0x3fe9_21fb {
        if ix < 0x3e40_0000 {
            return Some(x);
        }
        return Some(k_tan(x, 0.0, false));
    }
    let mut y = [0.0; 2];
    let n = rem_pio2(x, &mut y);
    Some(k_tan(y[0], y[1], n & 1 != 0))
}

/// The rational approximation shared by asin and acos.
fn asin_r(z: f64) -> f64 {
    const PS: [f64; 6] = [
        1.66666666666666657415e-01,
        -3.25565818622400915405e-01,
        2.01212532134862925881e-01,
        -4.00555345006794114027e-02,
        7.91534994289814532176e-04,
        3.47933107596021167570e-05,
    ];
    const QS: [f64; 4] = [
        -2.40339491173441421878e+00,
        2.02094576023350569471e+00,
        -6.88283971605453293030e-01,
        7.70381505559019352791e-02,
    ];
    let p = z * mla(
        z,
        mla(z, mla(z, mla(z, mla(z, PS[5], PS[4]), PS[3]), PS[2]), PS[1]),
        PS[0],
    );
    let q = mla(z, mla(z, mla(z, mla(z, QS[3], QS[2]), QS[1]), QS[0]), 1.0);
    p / q
}

const PIO2_HI: f64 = 1.57079632679489655800e+00;
const PIO2_LO: f64 = 6.12323399573676603587e-17;

/// `asin(x)` (asin.c); |x| > 1 calls `math_error` (declined).
pub(super) fn asin(x: f64) -> Option<f64> {
    if x.is_nan() {
        return None;
    }
    let hx = hi_word(x);
    let ix = hx & 0x7fff_ffff;
    if ix >= 0x3ff0_0000 {
        if (ix - 0x3ff0_0000) | lo_word(x) == 0 {
            return Some(mla(x, PIO2_HI, p2(-120)));
        }
        return None;
    }
    if ix < 0x3fe0_0000 {
        if (0x0010_0000..0x3e50_0000).contains(&ix) {
            return Some(x);
        }
        return Some(mla(x, asin_r(x * x), x));
    }
    let z = (1.0 - x.abs()) * 0.5;
    let s = z.sqrt();
    let r = asin_r(z);
    let x = if ix >= 0x3fef_3333 {
        PIO2_HI - mla(2.0, mla(s, r, s), -PIO2_LO)
    } else {
        let f = with_lo_word(s, 0);
        let c = mla(-f, f, z) / (s + f);
        0.5 * PIO2_HI - (mla(2.0 * s, r, -mla(-2.0, c, PIO2_LO)) - mla(-2.0, f, 0.5 * PIO2_HI))
    };
    Some(if hx >> 31 != 0 { -x } else { x })
}

/// `acos(x)` (acos.c); |x| > 1 calls `math_error` (declined).
pub(super) fn acos(x: f64) -> Option<f64> {
    if x.is_nan() {
        return None;
    }
    let hx = hi_word(x);
    let ix = hx & 0x7fff_ffff;
    if ix >= 0x3ff0_0000 {
        if (ix - 0x3ff0_0000) | lo_word(x) == 0 {
            return Some(if hx >> 31 != 0 {
                2.0 * PIO2_HI + f64::from(p2f(-120))
            } else {
                0.0
            });
        }
        return None;
    }
    if ix < 0x3fe0_0000 {
        if ix <= 0x3c60_0000 {
            return Some(PIO2_HI + f64::from(p2f(-120)));
        }
        return Some(PIO2_HI - (x - mla(-x, asin_r(x * x), PIO2_LO)));
    }
    if hx >> 31 != 0 {
        let z = (1.0 + x) * 0.5;
        let s = z.sqrt();
        let w = mla(asin_r(z), s, -PIO2_LO);
        return Some(2.0 * (PIO2_HI - (s + w)));
    }
    let z = (1.0 - x) * 0.5;
    let s = z.sqrt();
    let df = with_lo_word(s, 0);
    let c = mla(-df, df, z) / (s + df);
    let w = mla(asin_r(z), s, c);
    Some(2.0 * (df + w))
}

/// `atan(x)` (atan.c).
pub(super) fn atan(x: f64) -> Option<f64> {
    const ATANHI: [f64; 4] = [
        4.63647609000806093515e-01,
        7.85398163397448278999e-01,
        9.82793723247329054082e-01,
        1.57079632679489655800e+00,
    ];
    const ATANLO: [f64; 4] = [
        2.26987774529616870924e-17,
        3.06161699786838301793e-17,
        1.39033110312309984516e-17,
        6.12323399573676603587e-17,
    ];
    const AT: [f64; 11] = [
        3.33333333333329318027e-01,
        -1.99999999998764832476e-01,
        1.42857142725034663711e-01,
        -1.11111104054623557880e-01,
        9.09088713343650656196e-02,
        -7.69187620504482999495e-02,
        6.66107313738753120669e-02,
        -5.83357013379057348645e-02,
        4.97687799461593236017e-02,
        -3.65315727442169155270e-02,
        1.62858201153657823623e-02,
    ];
    if x.is_nan() {
        return None;
    }
    let mut ix = hi_word(x);
    let sign = ix >> 31 != 0;
    ix &= 0x7fff_ffff;
    if ix >= 0x4410_0000 {
        let z = ATANHI[3] + f64::from(p2f(-120));
        return Some(if sign { -z } else { z });
    }
    let mut x = x;
    let id;
    if ix < 0x3fdc_0000 {
        if ix < 0x3e40_0000 {
            return Some(x);
        }
        id = None;
    } else {
        x = x.abs();
        if ix < 0x3ff3_0000 {
            if ix < 0x3fe6_0000 {
                id = Some(0);
                x = mla(2.0, x, -1.0) / (2.0 + x);
            } else {
                id = Some(1);
                x = (x - 1.0) / (x + 1.0);
            }
        } else if ix < 0x4003_8000 {
            id = Some(2);
            x = (x - 1.5) / mla(1.5, x, 1.0);
        } else {
            id = Some(3);
            x = -1.0 / x;
        }
    }
    let z = x * x;
    let w = z * z;
    let s1 = z * mla(
        w,
        mla(
            w,
            mla(w, mla(w, mla(w, AT[10], AT[8]), AT[6]), AT[4]),
            AT[2],
        ),
        AT[0],
    );
    let s2 = w * mla(w, mla(w, mla(w, mla(w, AT[9], AT[7]), AT[5]), AT[3]), AT[1]);
    let Some(id) = id else {
        return Some(mla(-x, s1 + s2, x));
    };
    let z = ATANHI[id] - (mla(x, s1 + s2, -ATANLO[id]) - x);
    Some(if sign { -z } else { z })
}

/// `atan2(y, x)` (atan2.c).
pub(super) fn atan2(y: f64, x: f64) -> Option<f64> {
    const PI: f64 = 3.1415926535897931160E+00;
    const PI_LO: f64 = 1.2246467991473531772E-16;
    if x.is_nan() || y.is_nan() {
        return None;
    }
    let (mut ix, lx) = (hi_word(x), lo_word(x));
    let (mut iy, ly) = (hi_word(y), lo_word(y));
    if ix.wrapping_sub(0x3ff0_0000) | lx == 0 {
        return atan(y);
    }
    let m = ((iy >> 31) & 1) | ((ix >> 30) & 2);
    ix &= 0x7fff_ffff;
    iy &= 0x7fff_ffff;
    if iy | ly == 0 {
        return Some(match m {
            0 | 1 => y,
            2 => PI,
            _ => -PI,
        });
    }
    if ix | lx == 0 {
        return Some(if m & 1 != 0 { -PI / 2.0 } else { PI / 2.0 });
    }
    if ix == 0x7ff0_0000 {
        return Some(if iy == 0x7ff0_0000 {
            match m {
                0 => PI / 4.0,
                1 => -PI / 4.0,
                2 => 3.0 * PI / 4.0,
                _ => -3.0 * PI / 4.0,
            }
        } else {
            match m {
                0 => 0.0,
                1 => -0.0,
                2 => PI,
                _ => -PI,
            }
        });
    }
    if ix + (64 << 20) < iy || iy == 0x7ff0_0000 {
        return Some(if m & 1 != 0 { -PI / 2.0 } else { PI / 2.0 });
    }
    let z = if m & 2 != 0 && iy + (64 << 20) < ix {
        0.0
    } else {
        atan((y / x).abs())?
    };
    Some(match m {
        0 => z,
        1 => -z,
        2 => PI - (z - PI_LO),
        _ => (z - PI_LO) - PI,
    })
}

/// `__rem_pio2f`: x - n*pi/2 in double, returning n.
fn rem_pio2f(x: f32, y: &mut f64) -> i32 {
    const TOINT: f64 = 1.5 / f64::EPSILON;
    const PIO4: f64 = f64::from_bits(0x3fe9_21fb_6000_0000);
    const INVPIO2: f64 = 6.36619772367581382433e-01;
    const PIO2_1: f64 = 1.57079631090164184570e+00;
    const PIO2_1T: f64 = 1.58932547735281966916e-08;
    let u = x.to_bits();
    let ix = u & 0x7fff_ffff;
    if ix < 0x4dc9_0fdb {
        let xd = f64::from(x);
        let mut fn_ = barrier(mla(xd, INVPIO2, TOINT)) - TOINT;
        let mut n = fn_ as i32;
        *y = mla(-fn_, PIO2_1T, mla(-fn_, PIO2_1, xd));
        if *y < -PIO4 {
            n -= 1;
            fn_ -= 1.0;
            *y = mla(-fn_, PIO2_1T, mla(-fn_, PIO2_1, xd));
        } else if *y > PIO4 {
            n += 1;
            fn_ += 1.0;
            *y = mla(-fn_, PIO2_1T, mla(-fn_, PIO2_1, xd));
        }
        return n;
    }
    let e0 = (ix >> 23) as i32 - (0x7f + 23);
    let tx = [f64::from(f32::from_bits(ix - ((e0 as u32) << 23)))];
    let mut ty = [0f64; 2];
    let n = rem_pio2_large(&tx, &mut ty, e0, 1, 0);
    if u >> 31 != 0 {
        *y = -ty[0];
        return -n;
    }
    *y = ty[0];
    n
}

fn k_sindf(x: f64) -> f32 {
    const S1: f64 = f64::from_bits(0xbfc5_5555_5555_5555);
    const S2: f64 = f64::from_bits(0x3f81_1111_1111_1111);
    const S3: f64 = f64::from_bits(0xbf2a_01a0_1a01_a01a);
    const S4: f64 = f64::from_bits(0x3ec7_1de3_a556_c734);
    let z = x * x;
    if x.abs() < 7.8175831586122513e-03 {
        return (x * mla(S1, z, 1.0)) as f32;
    }
    let w = z * z;
    let r = mla(z, S4, S3);
    let s = z * x;
    mla(s * w, r, mla(s, mla(z, S2, S1), x)) as f32
}

fn k_cosdf(x: f64) -> f32 {
    const C0: f64 = f64::from_bits(0xbfe0_0000_0000_0000);
    const C1: f64 = f64::from_bits(0x3fa5_5555_5555_5555);
    const C2: f64 = f64::from_bits(0xbf56_c16c_16c1_6c17);
    const C3: f64 = f64::from_bits(0x3efa_01a0_1a01_a01a);
    const C4: f64 = f64::from_bits(0xbe92_7e4f_b778_9f5c);
    let z = x * x;
    if x.abs() < 7.8163146972656250e-03 {
        return mla(C0, z, 1.0) as f32;
    }
    mla(z, mla(z, mla(z, mla(z, mla(z, C4, C3), C2), C1), C0), 1.0) as f32
}

fn k_tandf(x: f64, odd: bool) -> f32 {
    const T: [f64; 6] = [
        f64::from_bits(0x3fd5_554d_3418_c99f),
        f64::from_bits(0x3fc1_12fd_3899_9f72),
        f64::from_bits(0x3fab_54c9_1d86_5afe),
        f64::from_bits(0x3f99_1df3_908c_33ce),
        f64::from_bits(0x3f68_5dad_fcec_f44e),
        f64::from_bits(0x3f83_62b9_bf97_1bcd),
    ];
    let z = x * x;
    let r = mla(z, T[5], T[4]);
    let t = mla(z, T[3], T[2]);
    let w = z * z;
    let s = z * x;
    let u = mla(z, T[1], T[0]);
    let r = mla(s * w, mla(w, r, t), mla(s, u, x));
    (if odd { -1.0 / r } else { r }) as f32
}

const S1PIO2: f64 = core::f64::consts::FRAC_PI_2;
const S2PIO2: f64 = 2.0 * core::f64::consts::FRAC_PI_2;
const S3PIO2: f64 = 3.0 * core::f64::consts::FRAC_PI_2;
const S4PIO2: f64 = 4.0 * core::f64::consts::FRAC_PI_2;

/// `sinf(x)` (sinf.c).
pub(super) fn sinf(x: f32) -> Option<f32> {
    if !x.is_finite() {
        return None;
    }
    let ix = x.to_bits() & 0x7fff_ffff;
    let sign = x.to_bits() >> 31 != 0;
    let xd = f64::from(x);
    if ix <= 0x3f49_0fda {
        if ix < 0x3980_0000 {
            return Some(x);
        }
        return Some(k_sindf(xd));
    }
    if ix <= 0x407b_53d1 {
        if ix <= 0x4016_cbe3 {
            return Some(if sign {
                -k_cosdf(xd + S1PIO2)
            } else {
                k_cosdf(xd - S1PIO2)
            });
        }
        return Some(k_sindf(if sign { -(xd + S2PIO2) } else { -(xd - S2PIO2) }));
    }
    if ix <= 0x40e2_31d5 {
        if ix <= 0x40af_eddf {
            return Some(if sign {
                k_cosdf(xd + S3PIO2)
            } else {
                -k_cosdf(xd - S3PIO2)
            });
        }
        return Some(k_sindf(if sign { xd + S4PIO2 } else { xd - S4PIO2 }));
    }
    let mut y = 0.0;
    let n = rem_pio2f(x, &mut y);
    Some(match n & 3 {
        0 => k_sindf(y),
        1 => k_cosdf(y),
        2 => k_sindf(-y),
        _ => -k_cosdf(y),
    })
}

/// `cosf(x)` (cosf.c).
pub(super) fn cosf(x: f32) -> Option<f32> {
    if !x.is_finite() {
        return None;
    }
    let ix = x.to_bits() & 0x7fff_ffff;
    let sign = x.to_bits() >> 31 != 0;
    let xd = f64::from(x);
    if ix <= 0x3f49_0fda {
        if ix < 0x3980_0000 {
            return Some(1.0);
        }
        return Some(k_cosdf(xd));
    }
    if ix <= 0x407b_53d1 {
        if ix > 0x4016_cbe3 {
            return Some(-k_cosdf(if sign { xd + S2PIO2 } else { xd - S2PIO2 }));
        }
        return Some(if sign {
            k_sindf(xd + S1PIO2)
        } else {
            k_sindf(S1PIO2 - xd)
        });
    }
    if ix <= 0x40e2_31d5 {
        if ix > 0x40af_eddf {
            return Some(k_cosdf(if sign { xd + S4PIO2 } else { xd - S4PIO2 }));
        }
        return Some(if sign {
            k_sindf(-xd - S3PIO2)
        } else {
            k_sindf(xd - S3PIO2)
        });
    }
    let mut y = 0.0;
    let n = rem_pio2f(x, &mut y);
    Some(match n & 3 {
        0 => k_cosdf(y),
        1 => k_sindf(-y),
        2 => -k_cosdf(y),
        _ => k_sindf(y),
    })
}

/// `tanf(x)` (tanf.c).
pub(super) fn tanf(x: f32) -> Option<f32> {
    if !x.is_finite() {
        return None;
    }
    let ix = x.to_bits() & 0x7fff_ffff;
    let sign = x.to_bits() >> 31 != 0;
    let xd = f64::from(x);
    if ix <= 0x3f49_0fda {
        if ix < 0x3980_0000 {
            return Some(x);
        }
        return Some(k_tandf(xd, false));
    }
    if ix <= 0x407b_53d1 {
        if ix <= 0x4016_cbe3 {
            return Some(k_tandf(if sign { xd + S1PIO2 } else { xd - S1PIO2 }, true));
        }
        return Some(k_tandf(if sign { xd + S2PIO2 } else { xd - S2PIO2 }, false));
    }
    if ix <= 0x40e2_31d5 {
        if ix <= 0x40af_eddf {
            return Some(k_tandf(if sign { xd + S3PIO2 } else { xd - S3PIO2 }, true));
        }
        return Some(k_tandf(if sign { xd + S4PIO2 } else { xd - S4PIO2 }, false));
    }
    let mut y = 0.0;
    let n = rem_pio2f(x, &mut y);
    Some(k_tandf(y, n & 1 != 0))
}

fn asinf_r(z: f32) -> f32 {
    const PS0: f32 = fl(1.66666672e-01);
    const PS1: f32 = fl(-5.11644611e-02);
    const PS2: f32 = fl(-1.21124933e-02);
    const PS3: f32 = fl(-3.58742251e-03);
    const QS1: f32 = fl(-7.56982703e-01);
    let p = z * mlaf(z, mlaf(z, mlaf(z, PS3, PS2), PS1), PS0);
    let q = mlaf(z, QS1, 1.0);
    p / q
}

/// `asinf(x)` (asinf.c).
pub(super) fn asinf(x: f32) -> Option<f32> {
    const PIO2: f64 = 1.570796326794896558e+00;
    const PIO4_HI: f32 = fl(0.785398125648);
    const PIO2_LO: f32 = fl(7.54978941586e-08);
    if x.is_nan() {
        return None;
    }
    let hx = x.to_bits();
    let ix = hx & 0x7fff_ffff;
    if ix >= 0x3f80_0000 {
        if ix == 0x3f80_0000 {
            return Some(mla(f64::from(x), PIO2, p2(-120)) as f32);
        }
        return None;
    }
    if ix < 0x3f00_0000 {
        if (0x0080_0000..0x3980_0000).contains(&ix) {
            return Some(x);
        }
        return Some(mlaf(x, asinf_r(x * x), x));
    }
    let z = (1.0 - x.abs()) * 0.5;
    let s = z.sqrt();
    let f = f32::from_bits(s.to_bits() & 0xffff_0000);
    let c = mlaf(-f, f, z) / (s + f);
    let x = PIO4_HI - (mlaf(2.0 * s, asinf_r(z), -mlaf(-2.0, c, PIO2_LO)) - mlaf(-2.0, f, PIO4_HI));
    Some(if hx >> 31 != 0 { -x } else { x })
}

/// `acosf(x)` (acosf.c).
pub(super) fn acosf(x: f32) -> Option<f32> {
    const PIO2_HI: f32 = fl(1.5707962513e+00);
    const PIO2_LO: f32 = fl(7.5497894159e-08);
    if x.is_nan() {
        return None;
    }
    let hx = x.to_bits();
    let ix = hx & 0x7fff_ffff;
    if ix >= 0x3f80_0000 {
        if ix == 0x3f80_0000 {
            return Some(if hx >> 31 != 0 {
                core::f64::consts::PI as f32
            } else {
                0.0
            });
        }
        return None;
    }
    if ix < 0x3f00_0000 {
        if ix <= 0x3280_0000 {
            return Some(core::f64::consts::FRAC_PI_2 as f32);
        }
        return Some(PIO2_HI - (x - mlaf(-x, asinf_r(x * x), PIO2_LO)));
    }
    if hx >> 31 != 0 {
        let z = (1.0 + x) * 0.5;
        let s = z.sqrt();
        return Some(2.0 * (PIO2_HI - (s + mlaf(asinf_r(z), s, -PIO2_LO))));
    }
    let z = (1.0 - x) * 0.5;
    let s = z.sqrt();
    let df = f32::from_bits(s.to_bits() & 0xffff_f000);
    let c = mlaf(-df, df, z) / (s + df);
    let w = mlaf(asinf_r(z), s, c);
    Some(2.0 * (df + w))
}

/// `atanf(x)` (atanf.c).
pub(super) fn atanf(x: f32) -> Option<f32> {
    const ATANHI: [f32; 4] = [
        fl(4.6364760399e-01),
        fl(7.8539812565e-01),
        fl(9.8279368877e-01),
        fl(1.5707962513e+00),
    ];
    const ATANLO: [f32; 4] = [
        fl(5.0121582440e-09),
        fl(3.7748947079e-08),
        fl(3.4473217170e-08),
        fl(7.5497894159e-08),
    ];
    const AT: [f32; 5] = [
        fl(3.3333328366e-01),
        fl(-1.9999158382e-01),
        fl(1.4253635705e-01),
        fl(-1.0648017377e-01),
        fl(6.1687607318e-02),
    ];
    if x.is_nan() {
        return None;
    }
    let mut ix = x.to_bits();
    let sign = ix >> 31 != 0;
    ix &= 0x7fff_ffff;
    if ix >= 0x4c80_0000 {
        let z = ATANHI[3] + p2f(-120);
        return Some(if sign { -z } else { z });
    }
    let mut x = x;
    let id;
    if ix < 0x3ee0_0000 {
        if ix < 0x3980_0000 {
            return Some(x);
        }
        id = None;
    } else {
        x = x.abs();
        if ix < 0x3f98_0000 {
            if ix < 0x3f30_0000 {
                id = Some(0);
                x = mlaf(2.0, x, -1.0) / (2.0 + x);
            } else {
                id = Some(1);
                x = (x - 1.0) / (x + 1.0);
            }
        } else if ix < 0x401c_0000 {
            id = Some(2);
            x = (x - 1.5) / mlaf(1.5, x, 1.0);
        } else {
            id = Some(3);
            x = -1.0 / x;
        }
    }
    let z = x * x;
    let w = z * z;
    let s1 = z * mlaf(w, mlaf(w, AT[4], AT[2]), AT[0]);
    let s2 = w * mlaf(w, AT[3], AT[1]);
    let Some(id) = id else {
        return Some(mlaf(-x, s1 + s2, x));
    };
    let z = ATANHI[id] - (mlaf(x, s1 + s2, -ATANLO[id]) - x);
    Some(if sign { -z } else { z })
}

/// `atan2f(y, x)` (atan2f.c).
pub(super) fn atan2f(y: f32, x: f32) -> Option<f32> {
    const PI: f32 = fl(3.1415927410e+00);
    const PI_LO: f32 = fl(-8.7422776573e-08);
    if x.is_nan() || y.is_nan() {
        return None;
    }
    let mut ix = x.to_bits();
    let mut iy = y.to_bits();
    if ix == 0x3f80_0000 {
        return atanf(y);
    }
    let m = ((iy >> 31) & 1) | ((ix >> 30) & 2);
    ix &= 0x7fff_ffff;
    iy &= 0x7fff_ffff;
    if iy == 0 {
        return Some(match m {
            0 | 1 => y,
            2 => PI,
            _ => -PI,
        });
    }
    if ix == 0 {
        return Some(if m & 1 != 0 { -PI / 2.0 } else { PI / 2.0 });
    }
    if ix == 0x7f80_0000 {
        return Some(if iy == 0x7f80_0000 {
            match m {
                0 => PI / 4.0,
                1 => -PI / 4.0,
                2 => 3.0 * PI / 4.0,
                _ => -3.0 * PI / 4.0,
            }
        } else {
            match m {
                0 => 0.0,
                1 => -0.0,
                2 => PI,
                _ => -PI,
            }
        });
    }
    if ix + (26 << 23) < iy || iy == 0x7f80_0000 {
        return Some(if m & 1 != 0 { -PI / 2.0 } else { PI / 2.0 });
    }
    let z = if m & 2 != 0 && iy + (26 << 23) < ix {
        0.0
    } else {
        atanf((y / x).abs())?
    };
    Some(match m {
        0 => z,
        1 => -z,
        2 => PI - (z - PI_LO),
        _ => (z - PI_LO) - PI,
    })
}
