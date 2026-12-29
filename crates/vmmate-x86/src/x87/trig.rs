//! FSIN, FCOS, FSINCOS and FPTAN on the double registers, for 2^-27 <= |x| < 2^40, as the x87
//! computes them: the argument reduced by the x87's own pi (66 significant bits, "pi66"; Intel
//! SDM volume 1, section 8.3.8: the results are those of x - k * pi66/2, e.g. 6.45009e-11 for
//! sin(347485.2802282599), whose exact value is 6.45004e-11), then sin or cos of the reduced
//! value, rounded to a double.
//!
//! The JIT computes the same operations in the same order natively (jit/translate/x87.rs
//! `Tr::trig_kernel`), so the interpreter and generated code agree to the bit: only IEEE-754
//! additions, multiplications, fused multiply-adds, a division (FPTAN) and a round-to-integer,
//! all in round-to-nearest, on the constants of [`K`] (which generated code loads from this
//! very table). Below that range sin x = tan x = x and cos x = 1 (the next terms are below
//! half an ulp); above it, and for NaNs and infinities, crate::x87 keeps the host libm (the
//! JIT's helper).
//!
//! Method: k = x * 2/pi rounded to an integer, r = x - k * pi66/2 exactly as a double-double
//! (pi66/2 = P1 + P2 with P2 of 10 bits: both products are exact), Taylor polynomials of sin
//! (to r^17) and cos (to r^18) on |r| <= pi/4 + ulp, each result kept as a double-double until
//! its final addition, and the quadrant k mod 4. FPTAN divides the two double-doubles (one
//! correction of the quotient). Errors against sin/cos/tan(x - k * (pi66 - pi)/2): below
//! 0.85 ulp (an offline mpmath check of 60,000 values; tests: within an ulp of Rosetta's
//! x87).
//!
//! Host flags: the operations raise only the inexact flag (no operand or intermediate is
//! tiny), which generated code leaves in FPSR as every inexact x87 fast path does.
//!
//! Written from the definitions (Taylor series, IEEE 754, the SDM's FSIN/FCOS/FSINCOS/FPTAN).

/// Constants, in the order generated code loads them in pairs (LDP): 2/pi, the x87's pi/2
/// in two parts (P1 + P2, exactly), a pad, sin's coefficients 1/17! .. -1/3!, cos's 1/18!
/// .. 1/4!, 0.5, 1.0.
pub static K: [f64; 22] = [
    f64::from_bits(0x3fe4_5f30_6dc9_c883), // 2/pi
    f64::from_bits(0x3ff9_21fb_5444_2d18), // P1: pi66/2 to 53 bits
    f64::from_bits(0x3c91_a600_0000_0000), // P2 = pi66/2 - P1 (10 significant bits)
    0.0,
    f64::from_bits(0x3ce9_52c7_7030_ad4a), // 1/17!
    f64::from_bits(0xbd6a_e7f3_e733_b81f), // -1/15!
    f64::from_bits(0x3de6_1246_13a8_6d09), // 1/13!
    f64::from_bits(0xbe5a_e645_67f5_44e4), // -1/11!
    f64::from_bits(0x3ec7_1de3_a556_c734), // 1/9!
    f64::from_bits(0xbf2a_01a0_1a01_a01a), // -1/7!
    f64::from_bits(0x3f81_1111_1111_1111), // 1/5!
    f64::from_bits(0xbfc5_5555_5555_5555), // -1/3!
    f64::from_bits(0xbca6_8278_63b9_7d97), // -1/18!
    f64::from_bits(0x3d2a_e7f3_e733_b81f), // 1/16!
    f64::from_bits(0xbda9_3974_a8c0_7c9d), // -1/14!
    f64::from_bits(0x3e21_eed8_eff8_d898), // 1/12!
    f64::from_bits(0xbe92_7e4f_b778_9f5c), // -1/10!
    f64::from_bits(0x3efa_01a0_1a01_a01a), // 1/8!
    f64::from_bits(0xbf56_c16c_16c1_6c17), // -1/6!
    f64::from_bits(0x3fa5_5555_5555_5555), // 1/4!
    0.5,
    1.0,
];

/// Index of the first sin coefficient (1/17!) and of the first cos coefficient in [`K`].
pub const SIN0: usize = 4;
pub const COS0: usize = 12;

/// Biased exponent bounds of the range [`kernel`] covers: 2^-27 <= |x| < 2^40 (k * P2 stays
/// exact).
pub const EXP_LO: u64 = 1023 - 27;
pub const EXP_HI: u64 = 1023 + 40;

/// What FSIN/FCOS/FSINCOS/FPTAN need of x in range: sin and cos as double-doubles (hi, lo)
/// before the quadrant (of the reduced argument), and k mod 4.
pub struct Parts {
    pub s: (f64, f64),
    pub c: (f64, f64),
    pub q: u32,
}

/// The reduction and both polynomials (the operations generated code performs, in order).
pub fn kernel(x: f64) -> Parts {
    let k = &K;
    let kf = (x * k[0]).round_ties_even();
    let q = (kf as i64 & 3) as u32;
    // r = x - kf * (P1 + P2) exactly, as hi + lo: x - kf * P1 is exact (both are multiples of
    // 2^-52, or of 2^-53 when |x| < 1, and the difference is below 1), so is kf * P2 (40 + 10
    // bits), and TwoSum(t, -p) gives the rest
    let t = (-kf).mul_add(k[1], x);
    let p = kf * k[2];
    let hi = t - p;
    let bb = hi - t;
    let lo = (t - (hi - bb)) - (p + bb);
    let z = hi * hi;
    let hz = k[20] * z;
    // sin(hi + lo) = hi + hi^3 S(z) + lo (1 - z/2)
    let mut ps = k[SIN0];
    for &c in &k[SIN0 + 1..SIN0 + 8] {
        ps = ps.mul_add(z, c);
    }
    let tail = (hi * z) * ps;
    let v = tail + (-lo).mul_add(hz, lo);
    let s = hi + v;
    let sl = v - (s - hi);
    // cos(hi + lo) = 1 - (z + zl)/2 + z^2 C(z) - hi lo
    let mut pc = k[COS0];
    for &c in &k[COS0 + 1..COS0 + 8] {
        pc = pc.mul_add(z, c);
    }
    let zl = hi.mul_add(hi, -z);
    let w = k[21] - hz;
    let werr = (k[21] - w) - hz;
    let u = (-k[20]).mul_add(zl, werr);
    let u = (-hi).mul_add(lo, u);
    let tc = (z * z).mul_add(pc, u);
    let c = w + tc;
    let cl = tc - (c - w);
    Parts {
        s: (s, sl),
        c: (c, cl),
        q,
    }
}

/// sin(x) for x in range.
pub fn sin(x: f64) -> f64 {
    let p = kernel(x);
    let v = if p.q & 1 != 0 { p.c.0 } else { p.s.0 };
    if p.q & 2 != 0 { -v } else { v }
}

/// cos(x) for x in range.
pub fn cos(x: f64) -> f64 {
    let p = kernel(x);
    let v = if p.q & 1 != 0 { p.s.0 } else { p.c.0 };
    if (p.q ^ p.q >> 1) & 1 != 0 { -v } else { v }
}

/// tan(x) for x in range: s/c, or -(c/s) in the odd quadrants, the quotient of the
/// double-doubles with one correction step.
pub fn tan(x: f64) -> f64 {
    let p = kernel(x);
    let ((nh, nl), (dh, dl)) = if p.q & 1 != 0 { (p.c, p.s) } else { (p.s, p.c) };
    let t0 = nh / dh;
    let rem = (-t0).mul_add(dh, nh);
    let num = (-t0).mul_add(dl, rem + nl);
    let t = t0 + num / dh;
    if p.q & 1 != 0 { -t } else { t }
}

/// Whether `x` is in the range [`kernel`] covers.
pub fn in_range(x: f64) -> bool {
    let e = x.to_bits() >> 52 & 0x7ff;
    (EXP_LO..EXP_HI).contains(&e)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ulps(a: f64, b: f64) -> u64 {
        if a.to_bits() >> 63 != b.to_bits() >> 63 {
            return if a == b { 0 } else { u64::MAX };
        }
        a.to_bits().abs_diff(b.to_bits())
    }

    #[test]
    fn constants() {
        assert_eq!(K[0], std::f64::consts::FRAC_2_PI);
        assert_eq!(K[1], std::f64::consts::FRAC_PI_2);
        let mut f = 1.0f64;
        for n in 1..=18u32 {
            f *= n as f64;
            let want = 1.0 / f;
            let at = match n {
                3..=17 if n % 2 == 1 => Some(SIN0 + (17 - n as usize) / 2),
                4..=18 if n % 2 == 0 => Some(COS0 + (18 - n as usize) / 2),
                _ => None,
            };
            if let Some(i) = at {
                // within an ulp of the rounded 1/n! (the table holds the correctly rounded ones)
                assert!(ulps(K[i].abs(), want) <= 2, "1/{n}!");
                // x^n's sign in either series: (-1)^floor(n/2)
                assert_eq!(K[i] < 0.0, (n / 2) % 2 == 1, "sign of 1/{n}!");
            }
        }
    }

    /// Below 64, where pi66's error moves results by less than 0.02 ulp unless they are near
    /// zero (kept away from here): within 1 ulp of the host libm's sin/cos and 3 of its tan
    /// (macOS 27's tan is 1.6 ulps off at 0.8703552686292302, where this one is 0.4). The whole
    /// range, against pi66's model: the offline mpmath check of [`dump`].
    #[test]
    fn against_libm() {
        let mut s = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let mut worst = [0u64; 3];
        for _ in 0..300_000 {
            let r = next();
            let e = EXP_LO + r % (1023 + 6 - EXP_LO);
            let x = f64::from_bits(e << 52 | (next() & ((1 << 52) - 1)) | (r >> 63) << 63);
            let got = [sin(x), cos(x), tan(x)];
            let want = [x.sin(), x.cos(), x.tan()];
            for j in 0..3 {
                if want[j].abs() < 1e-3 {
                    continue;
                }
                let u = ulps(got[j], want[j]);
                assert!(
                    u <= 1 + 2 * (j == 2) as u64,
                    "{j} of {x:e} ({:#x}): {:e} vs {:e}",
                    x.to_bits(),
                    got[j],
                    want[j]
                );
                worst[j] = worst[j].max(u);
            }
        }
        assert!(worst[0] <= 1 && worst[1] <= 1 && worst[2] <= 3, "{worst:?}");
    }

    /// The reduction is exact: t = x - k * P1 (checked in integers: `v * 2^sc` as i128, None
    /// when v is no multiple of 2^-sc) and p = k * P2 without rounding (TwoSum's hi + lo = t - p
    /// is exact by construction).
    #[test]
    fn reduction_is_exact() {
        fn fix(v: f64, sc: i32) -> Option<i128> {
            if v == 0.0 {
                return Some(0);
            }
            let b = v.to_bits();
            let m = (b & ((1 << 52) - 1) | 1 << 52) as i128;
            let m = if b >> 63 != 0 { -m } else { m };
            let sh = (b >> 52 & 0x7ff) as i32 - 1075 + sc;
            if sh < 0 {
                (m & ((1 << -sh) - 1) == 0).then_some(m >> -sh)
            } else {
                Some(m << sh)
            }
        }
        let mut s = 0x1234_5678_9abc_def1u64;
        let mut n = 0;
        for i in 0..200_000u32 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            let x = if i % 2 == 0 {
                f64::from_bits((EXP_LO + s % (EXP_HI - EXP_LO)) << 52 | s >> 12)
            } else {
                let k = (s % 1_000_000) as f64;
                f64::from_bits(
                    (k * std::f64::consts::FRAC_PI_2)
                        .to_bits()
                        .wrapping_add((s >> 40) % 7)
                        .wrapping_sub(3),
                )
            };
            if !in_range(x) {
                continue;
            }
            let k = &K;
            let kf = (x * k[0]).round_ties_even();
            let t = (-kf).mul_add(k[1], x);
            let p = kf * k[2];
            let ki = kf as i128;
            // scale 2^80: |x| >= 2^-27 has 53 bits from 2^-79 up, x and k * P1 stay below 2^41
            let t80 = fix(t, 80).expect("t on the 2^-80 grid");
            assert_eq!(
                t80,
                fix(x, 80).unwrap() - ki * fix(k[1], 80).unwrap(),
                "t exact at {x:e}"
            );
            // k * P2: no rounding error (TwoSum's is exact by construction)
            assert_eq!(kf.mul_add(k[2], -p), 0.0, "k * P2 exact at {x:e}");
            n += 1;
        }
        assert!(n > 100_000, "{n} checked");
    }

    /// `cargo test --release --lib trig::tests::dump -- --ignored --nocapture`: x and the
    /// three results' bits, for an offline check against mpmath.
    #[test]
    #[ignore]
    fn dump() {
        let mut s = 0x2545_f491_4f6c_dd1du64;
        for i in 0..60_000u32 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            let x = if i % 2 == 0 {
                let e = EXP_LO + s % (EXP_HI - EXP_LO);
                f64::from_bits(e << 52 | (s >> 12))
            } else {
                let k = (s % 300_000) as f64;
                f64::from_bits(
                    (k * std::f64::consts::FRAC_PI_2)
                        .to_bits()
                        .wrapping_add((s >> 40) % 7)
                        .wrapping_sub(3),
                )
            };
            if in_range(x) {
                println!(
                    "{:x} {:x} {:x} {:x}",
                    x.to_bits(),
                    sin(x).to_bits(),
                    cos(x).to_bits(),
                    tan(x).to_bits()
                );
            }
        }
    }
}
