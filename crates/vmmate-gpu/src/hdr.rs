//! HDR colour math for the executor's present path (HDR1): the SMPTE ST 2084 (PQ) transfer
//! function and the BT.709 to BT.2020 primaries. Kept beside the consumer because
//! vmmate-gpucmd is `no_std` (no `powf`); the wire types stay there and are re-exported.

use vmmate_gpucmd::hdr;
pub(crate) use vmmate_gpucmd::hdr::*;

// SMPTE ST 2084 constants.
const M1: f32 = 2610.0 / 16384.0;
const M2: f32 = 2523.0 / 4096.0 * 128.0;
const C1: f32 = 3424.0 / 4096.0;
const C2: f32 = 2413.0 / 4096.0 * 32.0;
const C3: f32 = 2392.0 / 4096.0 * 32.0;

/// The PQ inverse EOTF: cd/m2 to a code in 0..1 (clamped to 0..10,000 cd/m2).
pub fn nits_to_pq(nits: f32) -> f32 {
    let y = if nits.is_nan() {
        0.0
    } else {
        (nits / hdr::PQ_MAX_NITS).clamp(0.0, 1.0)
    };
    let p = y.powf(M1);
    ((C1 + C2 * p) / (1.0 + C3 * p)).powf(M2)
}

/// Linear BT.709 RGB to linear BT.2020 RGB (ITU-R BT.2087).
pub const BT709_TO_BT2020: [[f32; 3]; 3] = [
    [0.627_404, 0.329_283, 0.043_313],
    [0.069_097, 0.919_540, 0.011_362],
    [0.016_391, 0.088_013, 0.895_595],
];

/// `m` x `rgb`.
pub fn mul(m: &[[f32; 3]; 3], rgb: [f32; 3]) -> [f32; 3] {
    let row = |r: &[f32; 3]| r[0] * rgb[0] + r[1] * rgb[1] + r[2] * rgb[2];
    [row(&m[0]), row(&m[1]), row(&m[2])]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The PQ EOTF: a code in 0..1 to cd/m2 (0..10,000). NaN and codes outside 0..1 are clamped.
    fn pq_to_nits(code: f32) -> f32 {
        let e = if code.is_nan() {
            0.0
        } else {
            code.clamp(0.0, 1.0)
        };
        let p = e.powf(1.0 / M2);
        let num = (p - C1).max(0.0);
        let den = C2 - C3 * p;
        hdr::PQ_MAX_NITS * (num / den).powf(1.0 / M1)
    }

    /// Linear BT.2020 RGB to linear BT.709 RGB (the inverse of [`BT709_TO_BT2020`]).
    const BT2020_TO_BT709: [[f32; 3]; 3] = [
        [1.660_491, -0.587_641, -0.072_850],
        [-0.124_550, 1.1329, -0.008_349],
        [-0.018_151, -0.100_579, 1.118_73],
    ];

    #[test]
    fn pq_reference_points() {
        assert_eq!(pq_to_nits(0.0), 0.0);
        assert!((pq_to_nits(1.0) - 10_000.0).abs() < 0.5);
        // BT.2100: 100 cd/m2 is code 0.5081, 1000 cd/m2 is 0.7518
        assert!((nits_to_pq(100.0) - 0.508_1).abs() < 1e-3);
        assert!((nits_to_pq(1000.0) - 0.751_8).abs() < 1e-3);
        for n in [0.01f32, 1.0, 80.0, 100.0, 203.0, 600.0, 1000.0, 4000.0] {
            let back = pq_to_nits(nits_to_pq(n));
            assert!((back - n).abs() / n < 1e-3, "{n} -> {back}");
        }
        assert_eq!(pq_to_nits(f32::NAN), 0.0);
        assert_eq!(nits_to_pq(-5.0), nits_to_pq(0.0));
        assert!((nits_to_pq(1e9) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn primaries_matrices_invert_and_keep_white() {
        let white = mul(&BT709_TO_BT2020, [1.0, 1.0, 1.0]);
        for c in white {
            assert!((c - 1.0).abs() < 1e-4, "{white:?}");
        }
        for rgb in [[1.0f32, 0.0, 0.0], [0.0, 1.0, 0.0], [0.2, 0.5, 0.9]] {
            let back = mul(&BT2020_TO_BT709, mul(&BT709_TO_BT2020, rgb));
            for (a, b) in back.iter().zip(rgb) {
                assert!((a - b).abs() < 1e-4, "{rgb:?} -> {back:?}");
            }
        }
    }
}
