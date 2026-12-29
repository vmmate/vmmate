//! ClearView's host-testable half (docs/designs/d3d11-caps.md §4.2): the texel a colour
//! becomes in a view's format, by D3D's conversion rules (floats stored, *NORM clamped and
//! rounded, integer formats taking the colour as integral floats: truncated toward zero,
//! clamped to the range, NaN 0; sRGB encoded), and the plan for a list of app rectangles
//! (clamped to the view's extent, empty ones dropped, a list covering the view one whole
//! clear). Raw DXGI values; no Windows types.

/// What a ClearView rectangle list does to a view of `width` x `height` texels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Every rectangle is empty (or outside the view): nothing to clear.
    Nothing,
    /// The whole view (no rectangles, or one covering it).
    Whole,
    /// These rectangles, clamped to the view: [left, top, right, bottom], each non-empty.
    Rects(Vec<[u32; 4]>),
}

/// The plan for `rects` (D3D11_RECT: left, top, right, bottom as i32) on a view of
/// `width` x `height`. None or an empty list clears the whole view, as ClearView's NULL
/// rectangle array does.
pub fn plan(width: u32, height: u32, rects: Option<&[[i32; 4]]>) -> Plan {
    let Some(rects) = rects.filter(|r| !r.is_empty()) else {
        return Plan::Whole;
    };
    if width == 0 || height == 0 {
        return Plan::Nothing;
    }
    let clamp = |v: i32, max: u32| -> u32 { if v <= 0 { 0 } else { (v as u32).min(max) } };
    let mut out = Vec::new();
    for r in rects {
        let (l, t) = (clamp(r[0], width), clamp(r[1], height));
        let (rr, b) = (clamp(r[2], width), clamp(r[3], height));
        if l >= rr || t >= b {
            continue;
        }
        if l == 0 && t == 0 && rr == width && b == height {
            return Plan::Whole;
        }
        out.push([l, t, rr, b]);
    }
    if out.is_empty() {
        Plan::Nothing
    } else {
        Plan::Rects(out)
    }
}

/// How a format's channels are stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Float,
    Unorm,
    Snorm,
    Uint,
    Sint,
}

/// float -> IEEE half, round to nearest even (NaN stays NaN, overflow is infinity).
pub fn f16(x: f32) -> u16 {
    let b = x.to_bits();
    let sign = ((b >> 16) & 0x8000) as u16;
    let exp = ((b >> 23) & 0xff) as i32;
    let man = b & 0x7f_ffff;
    if exp == 0xff {
        return sign | 0x7c00 | if man != 0 { 0x200 } else { 0 };
    }
    let e = exp - 127 + 15;
    if e >= 0x1f {
        return sign | 0x7c00;
    }
    if e <= 0 {
        if e < -10 {
            return sign;
        }
        let m = man | 0x80_0000;
        let shift = (14 - e) as u32;
        let half = 1u32 << (shift - 1);
        let rem = m & ((1 << shift) - 1);
        let mut v = m >> shift;
        if rem > half || (rem == half && v & 1 == 1) {
            v += 1;
        }
        return sign | v as u16;
    }
    let mut v = ((e as u32) << 10) | (man >> 13);
    let rem = man & 0x1fff;
    if rem > 0x1000 || (rem == 0x1000 && v & 1 == 1) {
        v += 1;
    }
    sign | v as u16
}

/// float -> an unsigned small float with `mbits` mantissa bits and a 5-bit exponent (the
/// channels of R11G11B10_FLOAT): negatives are 0, NaN stays NaN, round to nearest even,
/// overflow is infinity.
fn small_float(x: f32, mbits: u32) -> u32 {
    let b = x.to_bits();
    let exp = ((b >> 23) & 0xff) as i32;
    let man = b & 0x7f_ffff;
    if exp == 0xff && man != 0 {
        return (0x1f << mbits) | 1;
    }
    if b >> 31 != 0 {
        return 0;
    }
    if exp == 0xff {
        return 0x1f << mbits;
    }
    let e = exp - 127 + 15;
    let drop = 23 - mbits;
    if e >= 0x1f {
        return 0x1f << mbits;
    }
    let (m, shift) = if e <= 0 {
        if e < -(mbits as i32) {
            return 0;
        }
        (man | 0x80_0000, drop + (1 - e) as u32)
    } else {
        (man, drop)
    };
    let half = 1u32 << (shift - 1);
    let rem = m & ((1u32 << shift) - 1);
    let mut v = m >> shift;
    if rem > half || (rem == half && v & 1 == 1) {
        v += 1;
    }
    if e > 0 {
        // a carry out of the mantissa moves into the exponent, as the format wants
        v += (e as u32) << mbits;
        v.min(0x1f << mbits)
    } else {
        v
    }
}

/// R9G9B9E5_SHAREDEXP of (r, g, b) (EXT_texture_shared_exponent's algorithm).
fn rgb9e5(c: [f32; 3]) -> u32 {
    const MAX: f32 = 65408.0; // (2^9 - 1) / 2^9 * 2^16
    let cl = |x: f32| if x.is_nan() { 0.0 } else { x.clamp(0.0, MAX) };
    let (r, g, b) = (cl(c[0]), cl(c[1]), cl(c[2]));
    let m = r.max(g).max(b);
    let floor_log2 = if m > 0.0 {
        ((m.to_bits() >> 23) & 0xff) as i32 - 127
    } else {
        -16
    };
    let mut exp = floor_log2.max(-16) + 1 + 15;
    let scale = |e: i32| 2f32.powi(e - 15 - 9);
    let mut denom = scale(exp);
    if (m / denom + 0.5).floor() as u32 == 512 {
        exp += 1;
        denom = scale(exp);
    }
    let q = |x: f32| ((x / denom + 0.5).floor() as u32).min(511);
    q(r) | (q(g) << 9) | (q(b) << 18) | ((exp as u32) << 27)
}

fn unorm(x: f32, bits: u32) -> u32 {
    let max = ((1u64 << bits) - 1) as f32;
    if x.is_nan() {
        return 0;
    }
    (x.clamp(0.0, 1.0) * max + 0.5).floor() as u32
}

fn snorm(x: f32, bits: u32) -> u32 {
    let max = ((1u64 << (bits - 1)) - 1) as f32;
    if x.is_nan() {
        return 0;
    }
    let v = (x.clamp(-1.0, 1.0) * max).round() as i32;
    (v as u32) & ((1u64 << bits) - 1) as u32
}

/// The colour as an integral float in `bits`-bit unsigned range (truncated, clamped, NaN 0).
fn uint(x: f32, bits: u32) -> u32 {
    let max = ((1u64 << bits) - 1) as f64;
    if x.is_nan() {
        return 0;
    }
    f64::from(x).trunc().clamp(0.0, max) as u32
}

/// As [`uint`], signed, in two's complement of `bits` bits.
fn sint(x: f32, bits: u32) -> u32 {
    let lo = -((1u64 << (bits - 1)) as f64);
    let hi = ((1u64 << (bits - 1)) - 1) as f64;
    if x.is_nan() {
        return 0;
    }
    let v = f64::from(x).trunc().clamp(lo, hi) as i64;
    (v as u64 & ((1u64 << bits) - 1)) as u32
}

/// Linear -> sRGB transfer function (D3D's FLOAT -> UNORM_SRGB conversion).
fn srgb(x: f32) -> f32 {
    if x.is_nan() {
        return 0.0;
    }
    let x = x.clamp(0.0, 1.0);
    if x <= 0.003_130_8 {
        x * 12.92
    } else {
        1.055 * x.powf(1.0 / 2.4) - 0.055
    }
}

/// One channel of `bits` bits stored as `kind`.
fn channel(x: f32, kind: Kind, bits: u32) -> u64 {
    u64::from(match (kind, bits) {
        (Kind::Float, 32) => x.to_bits(),
        (Kind::Float, 16) => u32::from(f16(x)),
        (Kind::Unorm, _) => unorm(x, bits),
        (Kind::Snorm, _) => snorm(x, bits),
        (Kind::Uint, _) => uint(x, bits),
        (Kind::Sint, _) => sint(x, bits),
        (Kind::Float, _) => 0,
    })
}

/// Little-endian bytes of `n` channels of `bits` each, from `c`.
fn uniform(c: [f32; 4], n: usize, kind: Kind, bits: u32) -> Vec<u8> {
    let bytes = (bits / 8) as usize;
    let mut v = Vec::with_capacity(n * bytes);
    for &x in c.iter().take(n) {
        v.extend_from_slice(&channel(x, kind, bits).to_le_bytes()[..bytes]);
    }
    v
}

/// Packs (value, bits) fields from bit 0 up into `bytes` little-endian bytes.
fn packed(fields: &[(u32, u32)], bytes: usize) -> Vec<u8> {
    let mut v = 0u64;
    let mut at = 0;
    for &(x, bits) in fields {
        v |= (u64::from(x) & ((1u64 << bits) - 1)) << at;
        at += bits;
    }
    v.to_le_bytes()[..bytes].to_vec()
}

/// The texel ClearView writes for colour `c` in a view of DXGI format `f`, or None for a
/// format it does not encode (typeless other than R32_TYPELESS, block-compressed, video,
/// depth with stencil). R32_TYPELESS is a raw buffer view: the red channel as an integral
/// unsigned value. A8_UNORM is one byte of alpha. Depth formats take the red channel as the
/// depth.
pub fn encode(f: u32, c: [f32; 4]) -> Option<Vec<u8>> {
    use Kind::*;
    let u = unorm;
    Some(match f {
        2 => uniform(c, 4, Float, 32),
        3 => uniform(c, 4, Uint, 32),
        4 => uniform(c, 4, Sint, 32),
        6 => uniform(c, 3, Float, 32),
        7 => uniform(c, 3, Uint, 32),
        8 => uniform(c, 3, Sint, 32),
        10 => uniform(c, 4, Float, 16),
        11 => uniform(c, 4, Unorm, 16),
        12 => uniform(c, 4, Uint, 16),
        13 => uniform(c, 4, Snorm, 16),
        14 => uniform(c, 4, Sint, 16),
        16 => uniform(c, 2, Float, 32),
        17 => uniform(c, 2, Uint, 32),
        18 => uniform(c, 2, Sint, 32),
        24 => packed(
            &[
                (u(c[0], 10), 10),
                (u(c[1], 10), 10),
                (u(c[2], 10), 10),
                (u(c[3], 2), 2),
            ],
            4,
        ),
        25 => packed(
            &[
                (uint(c[0], 10), 10),
                (uint(c[1], 10), 10),
                (uint(c[2], 10), 10),
                (uint(c[3], 2), 2),
            ],
            4,
        ),
        26 => packed(
            &[
                (small_float(c[0], 6), 11),
                (small_float(c[1], 6), 11),
                (small_float(c[2], 5), 10),
            ],
            4,
        ),
        28 => uniform(c, 4, Unorm, 8),
        29 => uniform([srgb(c[0]), srgb(c[1]), srgb(c[2]), c[3]], 4, Unorm, 8),
        30 => uniform(c, 4, Uint, 8),
        31 => uniform(c, 4, Snorm, 8),
        32 => uniform(c, 4, Sint, 8),
        34 => uniform(c, 2, Float, 16),
        35 => uniform(c, 2, Unorm, 16),
        36 => uniform(c, 2, Uint, 16),
        37 => uniform(c, 2, Snorm, 16),
        38 => uniform(c, 2, Sint, 16),
        39 | 42 => uniform(c, 1, Uint, 32),
        40 | 41 => uniform(c, 1, Float, 32),
        43 => uniform(c, 1, Sint, 32),
        49 => uniform(c, 2, Unorm, 8),
        50 => uniform(c, 2, Uint, 8),
        51 => uniform(c, 2, Snorm, 8),
        52 => uniform(c, 2, Sint, 8),
        54 => uniform(c, 1, Float, 16),
        55 | 56 => uniform(c, 1, Unorm, 16),
        57 => uniform(c, 1, Uint, 16),
        58 => uniform(c, 1, Snorm, 16),
        59 => uniform(c, 1, Sint, 16),
        61 => uniform(c, 1, Unorm, 8),
        62 => uniform(c, 1, Uint, 8),
        63 => uniform(c, 1, Snorm, 8),
        64 => uniform(c, 1, Sint, 8),
        65 => vec![u(c[3], 8) as u8],
        67 => rgb9e5([c[0], c[1], c[2]]).to_le_bytes().to_vec(),
        85 => packed(&[(u(c[2], 5), 5), (u(c[1], 6), 6), (u(c[0], 5), 5)], 2),
        86 => packed(
            &[
                (u(c[2], 5), 5),
                (u(c[1], 5), 5),
                (u(c[0], 5), 5),
                (u(c[3], 1), 1),
            ],
            2,
        ),
        87 => uniform([c[2], c[1], c[0], c[3]], 4, Unorm, 8),
        88 => uniform([c[2], c[1], c[0], 1.0], 4, Unorm, 8),
        91 => uniform([srgb(c[2]), srgb(c[1]), srgb(c[0]), c[3]], 4, Unorm, 8),
        93 => uniform([srgb(c[2]), srgb(c[1]), srgb(c[0]), 1.0], 4, Unorm, 8),
        115 => packed(
            &[
                (u(c[2], 4), 4),
                (u(c[1], 4), 4),
                (u(c[0], 4), 4),
                (u(c[3], 4), 4),
            ],
            2,
        ),
        _ => return None,
    })
}

/// Whether ClearView converts the colour of format `f` as integers (UINT / SINT views and
/// raw R32_TYPELESS buffer views): ClearUnorderedAccessViewUint takes [`uav_uint_values`].
pub fn is_integer(f: u32) -> bool {
    matches!(
        f,
        3 | 4
            | 7
            | 8
            | 12
            | 14
            | 17
            | 18
            | 25
            | 30
            | 32
            | 36
            | 38
            | 39
            | 42
            | 43
            | 50
            | 52
            | 57
            | 59
            | 62
            | 64
    )
}

/// Whether DXGI format `f` is a signed integer format (`*_SINT`).
pub fn is_signed_integer(f: u32) -> bool {
    matches!(f, 4 | 8 | 14 | 18 | 32 | 38 | 43 | 52 | 59 | 64)
}

/// The four values ClearUnorderedAccessViewUint takes for ClearView's colour on an integer
/// view of format `f`: each channel truncated toward zero and clamped to the channel's range
/// (NaN 0), signed channels in two's complement of their width (the executor writes the low
/// bits of each value).
pub fn uav_uint_values(f: u32, c: [f32; 4]) -> [u32; 4] {
    let (signed, bits) = match f {
        4 | 8 | 18 | 43 => (true, 32),
        12 | 36 | 57 => (false, 16),
        14 | 38 | 59 => (true, 16),
        30 | 50 | 62 => (false, 8),
        32 | 52 | 64 => (true, 8),
        25 => {
            return [
                uint(c[0], 10),
                uint(c[1], 10),
                uint(c[2], 10),
                uint(c[3], 2),
            ];
        }
        _ => (false, 32),
    };
    c.map(|x| if signed { sint(x, bits) } else { uint(x, bits) })
}

/// The four shader output values a rectangle clear draws with `c` on an integer render target
/// of format `f`: [`uav_uint_values`] with signed channels extended to 32 bits (a fragment
/// output is an `int4` whatever the channel's width).
pub fn rtv_int_values(f: u32, c: [f32; 4]) -> [u32; 4] {
    let shift = match f {
        14 | 38 | 59 => 16,
        32 | 52 | 64 => 24,
        _ => 0,
    };
    uav_uint_values(f, c).map(|v| (((v << shift) as i32) >> shift) as u32)
}

/// `texel` repeated over a `width` x `height` box, tightly packed (row pitch
/// `width * texel.len()`); None when the box's size does not fit the address space.
pub fn fill(texel: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let n = (texel.len() as u64)
        .checked_mul(u64::from(width))?
        .checked_mul(u64::from(height))?;
    let n = usize::try_from(n).ok()?;
    let mut v = vec![0u8; n];
    crate::format::fill_repeating(&mut v, texel);
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_plans_clamp_drop_and_cover() {
        assert_eq!(plan(8, 4, None), Plan::Whole);
        assert_eq!(plan(8, 4, Some(&[])), Plan::Whole);
        assert_eq!(plan(8, 4, Some(&[[0, 0, 8, 4]])), Plan::Whole);
        assert_eq!(plan(8, 4, Some(&[[-5, -5, 100, 100]])), Plan::Whole);
        assert_eq!(
            plan(8, 4, Some(&[[2, 2, 2, 3], [3, 1, 1, 2]])),
            Plan::Nothing
        );
        assert_eq!(plan(8, 4, Some(&[[9, 0, 12, 4]])), Plan::Nothing);
        assert_eq!(
            plan(8, 4, Some(&[[1, 1, 3, 2], [6, -1, 9, 9]])),
            Plan::Rects(vec![[1, 1, 3, 2], [6, 0, 8, 4]])
        );
        assert_eq!(
            plan(8, 4, Some(&[[i32::MIN, i32::MIN, i32::MAX, 1]])),
            Plan::Rects(vec![[0, 0, 8, 1]])
        );
        assert_eq!(plan(0, 4, Some(&[[0, 0, 1, 1]])), Plan::Nothing);
    }

    #[test]
    fn unorm_srgb_and_bgra_texels() {
        assert_eq!(
            encode(28, [1.0, 0.5, 0.0, 2.0]).unwrap(),
            [255, 128, 0, 255]
        );
        assert_eq!(
            encode(28, [f32::NAN, -1.0, f32::INFINITY, 0.0]).unwrap(),
            [0, 0, 255, 0]
        );
        // sRGB: 0.5 linear is 0.7354 encoded (188); alpha stays linear
        assert_eq!(
            encode(29, [0.5, 0.0, 1.0, 0.5]).unwrap(),
            [188, 0, 255, 128]
        );
        assert_eq!(encode(87, [1.0, 0.0, 0.0, 1.0]).unwrap(), [0, 0, 255, 255]);
        assert_eq!(encode(88, [0.0, 0.0, 1.0, 0.0]).unwrap(), [255, 0, 0, 255]);
        assert_eq!(encode(91, [0.5, 0.0, 0.0, 1.0]).unwrap(), [0, 0, 188, 255]);
        assert_eq!(encode(65, [0.0, 0.0, 0.0, 1.0]).unwrap(), [255]);
    }

    #[test]
    fn integer_views_take_integral_floats() {
        // 235.7 -> 235 (toward zero), out of range clamps, NaN 0
        assert_eq!(
            encode(30, [235.7, 300.0, -4.0, f32::NAN]).unwrap(),
            [235, 255, 0, 0]
        );
        assert_eq!(
            encode(32, [-200.0, 127.9, -1.5, 0.0]).unwrap(),
            [0x80, 127, 0xff, 0]
        );
        assert_eq!(
            encode(57, [70000.0, 0.0, 0.0, 0.0]).unwrap(),
            0xffffu16.to_le_bytes()
        );
        assert_eq!(
            encode(42, [4e9, 0.0, 0.0, 0.0]).unwrap(),
            4_000_000_000u32.to_le_bytes()
        );
        assert_eq!(
            encode(42, [f32::INFINITY, 0.0, 0.0, 0.0]).unwrap(),
            u32::MAX.to_le_bytes()
        );
        assert_eq!(
            encode(43, [-3e9, 0.0, 0.0, 0.0]).unwrap(),
            i32::MIN.to_le_bytes()
        );
        assert_eq!(uav_uint_values(64, [-1.0, 2.0, 3.0, 4.0]), [0xff, 2, 3, 4]);
        assert_eq!(
            uav_uint_values(42, [1.9, -2.0, 0.0, f32::NAN]),
            [1, 0, 0, 0]
        );
        assert_eq!(
            uav_uint_values(25, [2000.0, 5.0, 0.0, 9.0]),
            [1023, 5, 0, 3]
        );
        assert!(is_integer(42) && is_integer(39) && !is_integer(41) && !is_integer(28));
        let neg = [-1.0, -200.0, 5.0, 0.0];
        assert_eq!(rtv_int_values(32, neg).map(|v| v as i32), [-1, -128, 5, 0]);
        assert_eq!(rtv_int_values(38, neg).map(|v| v as i32), [-1, -200, 5, 0]);
        assert_eq!(rtv_int_values(43, neg).map(|v| v as i32), [-1, -200, 5, 0]);
        assert_eq!(rtv_int_values(30, [255.0; 4]), [255; 4]);
        for f in [4, 8, 14, 18, 32, 38, 43, 52, 59, 64] {
            assert!(is_signed_integer(f) && is_integer(f));
        }
        for f in [2, 3, 7, 12, 13, 17, 25, 28, 30, 36, 39, 41, 42, 50, 57, 62] {
            assert!(!is_signed_integer(f));
        }
    }

    #[test]
    fn float_and_packed_texels() {
        assert_eq!(f16(1.0), 0x3c00);
        assert_eq!(f16(-2.0), 0xc000);
        assert_eq!(f16(65504.0), 0x7bff);
        assert_eq!(f16(1e6), 0x7c00);
        assert_eq!(f16(f32::NAN) & 0x7e00, 0x7e00);
        assert_eq!(f16(5.960_464_5e-8), 1); // smallest subnormal
        assert_eq!(f16(1.0 + 1.0 / 2048.0), 0x3c00); // tie to even
        assert_eq!(
            encode(10, [1.0, 0.0, -2.0, 0.5]).unwrap(),
            [0, 0x3c, 0, 0, 0, 0xc0, 0, 0x38]
        );
        assert_eq!(
            encode(41, [1.5, 9.0, 9.0, 9.0]).unwrap(),
            1.5f32.to_le_bytes()
        );
        assert_eq!(
            encode(40, [0.25, 0.0, 0.0, 0.0]).unwrap(),
            0.25f32.to_le_bytes()
        );
        assert_eq!(encode(55, [1.0, 0.0, 0.0, 0.0]).unwrap(), [0xff, 0xff]);
        // 10:10:10:2 unorm, all ones
        assert_eq!(encode(24, [1.0; 4]).unwrap(), u32::MAX.to_le_bytes());
        // 11:11:10 float: 1.0 is exponent 15 in each channel
        let v = u32::from_le_bytes(
            encode(26, [1.0, 1.0, 1.0, 0.0])
                .unwrap()
                .try_into()
                .unwrap(),
        );
        assert_eq!(v & 0x7ff, 15 << 6);
        assert_eq!((v >> 11) & 0x7ff, 15 << 6);
        assert_eq!(v >> 22, 15 << 5);
        assert_eq!(encode(26, [-1.0, 0.0, 0.0, 0.0]).unwrap(), [0; 4]);
        // shared exponent: (1, 0.5, 0) is exponent 16 (bias 15), mantissas 256, 128, 0
        let v = u32::from_le_bytes(
            encode(67, [1.0, 0.5, 0.0, 0.0])
                .unwrap()
                .try_into()
                .unwrap(),
        );
        assert_eq!(
            (v & 0x1ff, (v >> 9) & 0x1ff, (v >> 18) & 0x1ff, v >> 27),
            (256, 128, 0, 16)
        );
        // B5G6R5: red in the top bits
        assert_eq!(
            encode(85, [1.0, 0.0, 0.0, 0.0]).unwrap(),
            0xf800u16.to_le_bytes()
        );
        assert_eq!(
            encode(86, [0.0, 0.0, 1.0, 1.0]).unwrap(),
            0x801fu16.to_le_bytes()
        );
        assert_eq!(
            encode(115, [1.0, 0.0, 0.0, 0.0]).unwrap(),
            0x0f00u16.to_le_bytes()
        );
        assert_eq!(
            encode(13, [-1.0, 1.0, 0.0, -0.5]).unwrap()[..4],
            [0x01, 0x80, 0xff, 0x7f]
        );
        assert!(encode(71, [0.0; 4]).is_none() && encode(45, [0.0; 4]).is_none());
        assert!(encode(27, [0.0; 4]).is_none());
    }

    #[test]
    fn fills_are_tight_and_checked() {
        assert_eq!(
            fill(&[1, 2], 3, 2).unwrap(),
            [1, 2, 1, 2, 1, 2, 1, 2, 1, 2, 1, 2]
        );
        assert_eq!(fill(&[7; 4], 0, 9).unwrap(), Vec::<u8>::new());
        if usize::BITS == 32 {
            assert!(fill(&[0; 16], u32::MAX, u32::MAX).is_none());
        }
    }
}
