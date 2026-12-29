//! The bytes one element of a view has after a clear.

/// How a view interprets its buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewFormat {
    /// A byte address view: elements of 32 bits.
    Raw,
    /// A structured view, of any stride (always a multiple of 4).
    Structured,
    /// A typed view, by its `DXGI_FORMAT` number.
    Typed(u32),
}

/// The four values of a clear call.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ClearValue {
    /// `ClearUnorderedAccessViewUint`: bits, copied without conversion.
    Uint([u32; 4]),
    /// `ClearUnorderedAccessViewFloat`: converted to the view's format.
    Float([f32; 4]),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClearError {
    /// The format has no typed view that can be cleared, or its float clear is not implemented.
    UnsupportedFormat(u32),
    /// A float clear of a raw, structured or integer view. Direct3D ignores the call.
    FloatOnNonFloat,
    /// The view reaches past the end of the buffer.
    OutOfBounds,
    /// The view's length is not a whole number of elements.
    PartialElement,
}

impl std::fmt::Display for ClearError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClearError::UnsupportedFormat(n) => write!(f, "DXGI format {n} cannot be cleared"),
            ClearError::FloatOnNonFloat => f.write_str("a float clear of a view without floats"),
            ClearError::OutOfBounds => f.write_str("the view ends past the buffer"),
            ClearError::PartialElement => f.write_str("the view ends inside an element"),
        }
    }
}

impl std::error::Error for ClearError {}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Int,
    Float,
    Unorm,
    Snorm,
    /// Three mantissas and one exponent.
    SharedExponent,
}

/// The channels from the lowest bit up, as (index into the clear value, bits).
type Channels = &'static [(usize, u32)];

const RGBA32: Channels = &[(0, 32), (1, 32), (2, 32), (3, 32)];
const RGB32: Channels = &[(0, 32), (1, 32), (2, 32)];
const RG32: Channels = &[(0, 32), (1, 32)];
const R32: Channels = &[(0, 32)];
const RGBA16: Channels = &[(0, 16), (1, 16), (2, 16), (3, 16)];
const RG16: Channels = &[(0, 16), (1, 16)];
const R16: Channels = &[(0, 16)];
const RGBA8: Channels = &[(0, 8), (1, 8), (2, 8), (3, 8)];
const RG8: Channels = &[(0, 8), (1, 8)];
const R8: Channels = &[(0, 8)];

/// The formats a typed view of a buffer can have, by their numbers in `dxgiformat.h`.
fn layout(dxgi: u32) -> Option<(Kind, Channels)> {
    Some(match dxgi {
        2 => (Kind::Float, RGBA32),
        3 | 4 => (Kind::Int, RGBA32),
        6 => (Kind::Float, RGB32),
        7 | 8 => (Kind::Int, RGB32),
        10 => (Kind::Float, RGBA16),
        11 => (Kind::Unorm, RGBA16),
        12 | 14 => (Kind::Int, RGBA16),
        13 => (Kind::Snorm, RGBA16),
        16 => (Kind::Float, RG32),
        17 | 18 => (Kind::Int, RG32),
        24 => (Kind::Unorm, &[(0, 10), (1, 10), (2, 10), (3, 2)]),
        25 => (Kind::Int, &[(0, 10), (1, 10), (2, 10), (3, 2)]),
        26 => (Kind::Float, &[(0, 11), (1, 11), (2, 10)]),
        28 => (Kind::Unorm, RGBA8),
        30 | 32 => (Kind::Int, RGBA8),
        31 => (Kind::Snorm, RGBA8),
        34 => (Kind::Float, RG16),
        35 => (Kind::Unorm, RG16),
        36 | 38 => (Kind::Int, RG16),
        37 => (Kind::Snorm, RG16),
        41 => (Kind::Float, R32),
        42 | 43 => (Kind::Int, R32),
        49 => (Kind::Unorm, RG8),
        50 | 52 => (Kind::Int, RG8),
        51 => (Kind::Snorm, RG8),
        54 => (Kind::Float, R16),
        56 => (Kind::Unorm, R16),
        57 | 59 => (Kind::Int, R16),
        58 => (Kind::Snorm, R16),
        61 => (Kind::Unorm, R8),
        62 | 64 => (Kind::Int, R8),
        63 => (Kind::Snorm, R8),
        65 => (Kind::Unorm, &[(3, 8)]),
        67 => (Kind::SharedExponent, &[(0, 9), (1, 9), (2, 9), (3, 5)]),
        85 => (Kind::Unorm, &[(2, 5), (1, 6), (0, 5)]),
        86 => (Kind::Unorm, &[(2, 5), (1, 5), (0, 5), (3, 1)]),
        87 => (Kind::Unorm, &[(2, 8), (1, 8), (0, 8), (3, 8)]),
        115 => (Kind::Unorm, &[(2, 4), (1, 4), (0, 4), (3, 4)]),
        _ => return None,
    })
}

/// The bytes of one element: 1, 2, 4, 8, 12 or 16 of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pattern {
    bytes: [u8; 16],
    len: u8,
}

impl Pattern {
    pub(crate) const ZERO: Self = Self {
        bytes: [0; 16],
        len: 1,
    };

    pub fn new(format: ViewFormat, value: ClearValue) -> Result<Self, ClearError> {
        let ViewFormat::Typed(dxgi) = format else {
            // only the first value counts, and it fills every 32 bits of the view
            let ClearValue::Uint(v) = value else {
                return Err(ClearError::FloatOnNonFloat);
            };
            return Ok(Self::from_bits(u128::from(v[0]), 32));
        };
        let (kind, channels) = layout(dxgi).ok_or(ClearError::UnsupportedFormat(dxgi))?;
        let mut element = 0u128;
        let mut at = 0;
        for &(component, bits) in channels {
            let channel = match value {
                ClearValue::Uint(v) => v[component],
                ClearValue::Float(v) => {
                    let v = flush_denormal(v[component]);
                    match kind {
                        Kind::Float => to_float(v, bits),
                        Kind::Unorm => to_unorm(v, bits),
                        Kind::Snorm => to_snorm(v, bits),
                        Kind::Int => return Err(ClearError::FloatOnNonFloat),
                        Kind::SharedExponent => return Err(ClearError::UnsupportedFormat(dxgi)),
                    }
                }
            };
            element |= (u128::from(channel) & ((1 << bits) - 1)) << at;
            at += bits;
        }
        Ok(Self::from_bits(element, at))
    }

    fn from_bits(element: u128, bits: u32) -> Self {
        Self {
            bytes: element.to_le_bytes(),
            len: (bits / 8) as u8,
        }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }

    /// The byte that all of them equal.
    pub fn single_byte(&self) -> Option<u8> {
        let first = self.bytes[0];
        self.bytes().iter().all(|b| *b == first).then_some(first)
    }
}

/// Direct3D sets denormal inputs of a float clear to 0 and keeps their sign.
fn flush_denormal(v: f32) -> f32 {
    if v.is_subnormal() {
        0f32.copysign(v)
    } else {
        v
    }
}

/// Clamped, scaled and rounded to nearest; NaN is 0.
fn to_unorm(v: f32, bits: u32) -> u32 {
    let max = f64::from((1u32 << bits) - 1);
    // the cast truncates and turns NaN into 0
    (f64::from(v).clamp(0.0, 1.0) * max + 0.5) as u32
}

/// As [`to_unorm`], from -1 to 1, with halves rounded away from 0. Two's complement.
fn to_snorm(v: f32, bits: u32) -> u32 {
    let max = f64::from((1u32 << (bits - 1)) - 1);
    let scaled = f64::from(v).clamp(-1.0, 1.0) * max;
    (scaled + 0.5f64.copysign(scaled)) as i32 as u32
}

/// To the 32, 16, 11 or 10 bit float format. The last two have no sign and turn negative numbers
/// into 0. Rounds towards 0, so a number that is too large becomes the largest finite one.
fn to_float(v: f32, bits: u32) -> u32 {
    let source = v.to_bits();
    let (sign, mantissa_bits) = match bits {
        32 => return source,
        16 => (source >> 31 << 15, 10),
        _ => (0, bits - 5),
    };
    let infinity = 31 << mantissa_bits;
    if v.is_nan() {
        return sign | infinity | 1 << (mantissa_bits - 1);
    }
    if bits != 16 && v.is_sign_negative() {
        return 0;
    }
    if v.is_infinite() {
        return sign | infinity;
    }
    let exponent = (source >> 23 & 0xff) as i32 - 127;
    let mantissa = source & 0x7f_ffff;
    let drop = 23 - mantissa_bits;
    sign | match exponent {
        16.. => infinity - 1,
        -14..=15 => ((exponent + 15) as u32) << mantissa_bits | mantissa >> drop,
        // a denormal of the small format: the leading 1 becomes part of the mantissa
        _ => (mantissa | 1 << 23)
            .checked_shr(drop + (-14 - exponent) as u32)
            .unwrap_or(0),
    }
}
