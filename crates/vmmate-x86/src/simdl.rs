//! SIMDLOWER (`jit::Config::simd_lower`, docs/designs/xlat-2x-plan.md 9): RCPPS/RCPSS and
//! RSQRTPS/RSQRTSS as the lowered JIT code computes them, for the interpreter to answer with the
//! same bits. The estimate is FRECPE / FRSQRTE on the operand widened to double (FPCR.AH = 0:
//! 8 fraction bits, the Arm pseudocode's RecipEstimate / RecipSqrtEstimate), then one Newton
//! step in double, where every operation is exact (no rounding, so no flag and no MXCSR.RC
//! effect), then the double truncated to single by integer work. x86 allows any value within
//! 1.5 * 2^-12 relative error; this one is within about 2^-15.9.
//!
//! The operands here are the non-special ones (normal, positive for RSQRT, and for RCP below
//! [`RCP_LIMIT`]); the interpreter and the JIT choose the special results by themselves.

/// RCP operands with `|b| >= RCP_LIMIT` give a zero of their sign: the reciprocal would be
/// below 2^-126 (1 + 2^-11) (1 - 2^-16), inside x86's implementation-defined band
/// [0x7e7f_d000, 0x7e80_0c01] where a tiny result is flushed, and never a denormal below it.
pub const RCP_LIMIT: u32 = 0x7e7f_e000;

/// RecipEstimate (Arm ARM, without FEAT_RPRES): the 8-bit fraction for a 9-bit `256 + f`.
const RECIP: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let a = (256 + i as u64) * 2 + 1;
        let r = ((1 << 19) / a).div_ceil(2);
        t[i] = (r & 0xff) as u8;
        i += 1;
    }
    t
};

/// RecipSqrtEstimate (Arm ARM, without FEAT_RPRES): the 8-bit fraction for a 9-bit operand
/// `128..512` (`128 + f` for an odd biased exponent, i.e. an even power of two, `256 + f` for
/// an even one).
const RSQRT: [u8; 512] = {
    let mut t = [0u8; 512];
    let mut i = 128;
    while i < 512 {
        let mut a = i as u64;
        if a < 256 {
            a = a * 2 + 1;
        } else {
            a = (a >> 1) << 1;
            a = (a + 1) * 2;
        }
        let mut b = 512u64;
        while a * (b + 1) * (b + 1) < 1 << 28 {
            b += 1;
        }
        t[i] = (b.div_ceil(2) & 0xff) as u8;
        i += 1;
    }
    t
};

/// FRECPE on a normal double whose reciprocal is normal.
pub fn frecpe(d: u64) -> u64 {
    let exp = (d >> 52) & 0x7ff;
    let f = (d >> 44) & 0xff;
    d & 1 << 63 | (2045 - exp) << 52 | (RECIP[f as usize] as u64) << 44
}

/// FRSQRTE on a positive normal double.
pub fn frsqrte(d: u64) -> u64 {
    let exp = (d >> 52) & 0x7ff;
    let i = if exp & 1 == 0 {
        256 + ((d >> 44) & 0xff)
    } else {
        128 + ((d >> 45) & 0x7f)
    };
    ((3068 - exp) / 2) << 52 | (RSQRT[i as usize] as u64) << 44
}

/// A double in single range truncated to single (the JIT's USHR #29, SUB of the rebias, XTN):
/// the sign is dropped, the caller ORs the operand's.
fn narrow(x: f64) -> u32 {
    ((x.to_bits() >> 29) - (896 << 23)) as u32
}

/// RCPSS's value for a non-special operand (normal, `|b| < RCP_LIMIT`).
pub fn rcp(b: u32) -> u32 {
    let d = f32::from_bits(b) as f64;
    let x0 = f64::from_bits(frecpe(d.to_bits()));
    // FRECPS: 2 - d * x0 fused (exact), then x0 times it (exact)
    let e = (-d).mul_add(x0, 2.0);
    narrow(x0 * e) | b & 0x8000_0000
}

/// RSQRTSS's value for a non-special operand (positive and normal).
pub fn rsqrt(b: u32) -> u32 {
    let d = f32::from_bits(b) as f64;
    let x0 = f64::from_bits(frsqrte(d.to_bits()));
    // d * x0 (exact), FRSQRTS: (3 - d * x0 * x0) / 2 fused (exact), then x0 times it (exact)
    let p = d * x0;
    let s = (-p).mul_add(x0, 3.0) * 0.5;
    narrow(x0 * s)
}
