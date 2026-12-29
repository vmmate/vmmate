//! G-COVER coverage-proven `Load -> DontCare` for full-screen first draws:
//! mode/stats types, format/write-mask/attribute helpers, watertight screen-coverage
//! geometry prover, deferred-pass command whitelists, and executor integration.

use crate::bind::{Cb, Range};
use crate::pipeline::COLOR_SLOTS;
use crate::{Executor, Pass};
use vmmate_dxbc::cover::{MAX_CB_SLOTS, MAX_INPUTS, ShaderCover, VsCover};
use vmmate_gpucmd::cmd::{Cmd, Ext, ShaderStage};
use vmmate_gpucmd::occlusion::Occlusion;
use vmmate_metal::{
    AttachmentBlend, CompareFunction, CullMode, DepthClip, FillMode, Load, PixelFormat, Primitive,
    VertexFormat, Winding, write_mask,
};

/// Operating mode of `VMMATE_TBDR_COVER` (default `Off`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CoverMode {
    /// Default: byte-identical to main (no lazy open on non-empty passes, no analysis).
    #[default]
    Off,
    /// Observe-only: runs the exact prover on the first draw of each candidate pass and
    /// prints `vmmate-gpu tbdr cover (Log): ...` without altering load actions.
    Log,
    /// Active: defers `open_pass()` until the first draw of eligible passes and upgrades
    /// proved `Load::Load` colour slots to `Load::DontCare`.
    On,
}

impl CoverMode {
    pub fn parse(v: Option<&str>) -> Self {
        let Some(s) = v else {
            return Self::Off;
        };
        match s.trim().to_ascii_lowercase().as_str() {
            "1" | "on" | "true" => Self::On,
            "log" | "dry" => Self::Log,
            _ => Self::Off,
        }
    }

    pub fn from_env() -> Self {
        Self::parse(vmmate_brand::var("VMMATE_TBDR_COVER").ok().as_deref())
    }

    #[inline]
    pub fn is_on(self) -> bool {
        matches!(self, Self::On)
    }

    #[inline]
    pub fn is_observing(self) -> bool {
        !matches!(self, Self::Off)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Log => "Log",
            Self::On => "On",
        }
    }
}

/// Why a candidate pass's first draw did not prove full-screen colour overwrite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CoverReject {
    Blend = 0,
    WriteMask = 1,
    DepthStencil = 2,
    ScissorOrViewport = 3,
    PsDiscardOrCov = 4,
    PsUnwritten = 5,
    VsUnprovable = 6,
    GeometryUncovered = 7,
    VertexCountOrTopology = 8,
    PipelineStageOrInstanced = 9,
    BufferUnavailable = 10,
    Other = 11,
}

impl CoverReject {
    pub const COUNT: usize = 12;
}

/// Cumulative G-COVER counters printed per `VMMATE_GPU_STATS` window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CoverStats {
    pub candidates: u64,
    pub proved_passes: u64,
    pub proved_loads: u64,
    pub proved_bytes: u64,
    pub proved_static: u64,
    pub proved_eval: u64,
    pub rejected: [u64; CoverReject::COUNT],
}

impl CoverStats {
    pub fn record_proved(&mut self, slots: u32, bytes: u64, is_static: bool) {
        self.candidates = self.candidates.saturating_add(1);
        self.proved_passes = self.proved_passes.saturating_add(1);
        self.proved_loads = self.proved_loads.saturating_add(u64::from(slots));
        self.proved_bytes = self.proved_bytes.saturating_add(bytes);
        if is_static {
            self.proved_static = self.proved_static.saturating_add(1);
        } else {
            self.proved_eval = self.proved_eval.saturating_add(1);
        }
    }

    pub fn record_rejected(&mut self, why: CoverReject) {
        self.candidates = self.candidates.saturating_add(1);
        let idx = why as usize;
        self.rejected[idx] = self.rejected[idx].saturating_add(1);
    }

    pub fn rejected_total(&self) -> u64 {
        self.rejected.iter().sum()
    }

    pub fn format_line(&self, mode: CoverMode, frames: u64) -> Option<String> {
        if !mode.is_observing() || self.candidates == 0 || frames == 0 {
            return None;
        }
        let f = frames as f64;
        let mb = self.proved_bytes as f64 / (1024.0 * 1024.0) / f;
        let verb = if mode.is_on() { "saved" } else { "eligible" };
        let r = |why: CoverReject| self.rejected[why as usize] as f64 / f;
        Some(format!(
            "vmmate-gpu tbdr cover ({}): cand {:.1}/f proved {:.1}/f \
             (static {:.1}, eval {:.1}) {:.1} loads/f {:.2} MB/f {}; \
             reject: blend {:.1} mask {:.1} depth {:.1} clip {:.1} ps {:.1} \
             unwr {:.1} vs {:.1} geom {:.1} topo {:.1} stage {:.1} buf {:.1} other {:.1}",
            mode.label(),
            self.candidates as f64 / f,
            self.proved_passes as f64 / f,
            self.proved_static as f64 / f,
            self.proved_eval as f64 / f,
            self.proved_loads as f64 / f,
            mb,
            verb,
            r(CoverReject::Blend),
            r(CoverReject::WriteMask),
            r(CoverReject::DepthStencil),
            r(CoverReject::ScissorOrViewport),
            r(CoverReject::PsDiscardOrCov),
            r(CoverReject::PsUnwritten),
            r(CoverReject::VsUnprovable),
            r(CoverReject::GeometryUncovered),
            r(CoverReject::VertexCountOrTopology),
            r(CoverReject::PipelineStageOrInstanced),
            r(CoverReject::BufferUnavailable),
            r(CoverReject::Other),
        ))
    }
}

/// Required `MTLColorWriteMask` bits to overwrite every channel stored in `fmt`.
/// Exhaustive match over every [`PixelFormat`] variant (no wildcard): returns `0xFF`
/// (impossible for a 4-bit write mask) for non-renderable, depth, compressed, or
/// alpha-only formats.
pub fn format_stored_channels(fmt: PixelFormat) -> u8 {
    use PixelFormat::*;
    const R: u8 = write_mask::RED;
    const RG: u8 = write_mask::RED | write_mask::GREEN;
    const RGB: u8 = write_mask::RED | write_mask::GREEN | write_mask::BLUE;
    const RGBA: u8 = write_mask::ALL;

    match fmt {
        R8Unorm | R8Snorm | R8Uint | R8Sint | R16Unorm | R16Snorm | R16Uint | R16Sint
        | R16Float | R32Uint | R32Sint | R32Float => R,

        Rg8Unorm | Rg8Snorm | Rg8Uint | Rg8Sint | Rg16Unorm | Rg16Snorm | Rg16Uint | Rg16Sint
        | Rg16Float | Rg32Uint | Rg32Sint | Rg32Float => RG,

        B5G6R5Unorm | Rg11b10Float => RGB,

        ABGR4Unorm | BGR5A1Unorm | Rgba8Unorm | Rgba8UnormSrgb | Rgba8Snorm | Rgba8Uint
        | Rgba8Sint | Bgra8Unorm | Bgra8UnormSrgb | Rgb10a2Unorm | Rgb10a2Uint | Bgr10a2Unorm
        | Rgba16Unorm | Rgba16Snorm | Rgba16Uint | Rgba16Sint | Rgba16Float | Rgba32Uint
        | Rgba32Sint | Rgba32Float => RGBA,

        // Non-renderable, alpha-only, shared-exponent, block-compressed, or depth/stencil.
        A8Unorm | Rgb9e5Float | Bc1Rgba | Bc1RgbaSrgb | Bc2Rgba | Bc2RgbaSrgb | Bc3Rgba
        | Bc3RgbaSrgb | Bc4RUnorm | Bc4RSnorm | Bc5RgUnorm | Bc5RgSnorm | Bc6hRgbFloat
        | Bc6hRgbUfloat | Bc7RgbaUnorm | Bc7RgbaUnormSrgb | Depth16Unorm | Depth32Float
        | Depth32FloatStencil8 | X32Stencil8 => 0xFF,
    }
}

/// True iff `ab` has blending disabled, does not set `ALPHA_TO_RED` or any sentinel bit
/// outside `write_mask::ALL`, and writes every channel stored by `fmt`.
pub fn write_mask_covers_format(ab: AttachmentBlend, fmt: PixelFormat) -> bool {
    if ab.blend.is_some() {
        return false;
    }
    // Reject ALPHA_TO_RED (0x10) and any other non-channel sentinel bits.
    if (ab.write_mask & !write_mask::ALL) != 0 {
        return false;
    }
    let need = format_stored_channels(fmt);
    need != 0xFF && (ab.write_mask & need) == need
}

// ---------------------------------------------------------------------------
// Vertex attribute decoding into typeless DXBC [u32; 4] register words
// ---------------------------------------------------------------------------

#[inline]
fn read_u16_le(bytes: &[u8], off: usize) -> Option<u16> {
    let b: [u8; 2] = bytes.get(off..off + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(b))
}

#[inline]
fn read_u32_le(bytes: &[u8], off: usize) -> Option<u32> {
    let b: [u8; 4] = bytes.get(off..off + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(b))
}

#[inline]
fn f16_to_f32(bits: u16) -> f32 {
    let sign = (u32::from(bits >> 15)) << 31;
    let exp = (bits >> 10) & 0x1F;
    let frac = bits & 0x3FF;
    match exp {
        0 => {
            if frac == 0 {
                f32::from_bits(sign)
            } else {
                // Subnormal binary16: value = (-1)^sign * 2^-14 * (frac / 2^10)
                let mut f = u32::from(frac);
                let mut e = 127u32 - 14;
                while (f & 0x400) == 0 {
                    f <<= 1;
                    e -= 1;
                }
                f &= 0x3FF;
                f32::from_bits(sign | (e << 23) | (f << 13))
            }
        }
        31 => {
            if frac == 0 {
                f32::from_bits(sign | 0x7F80_0000)
            } else {
                f32::from_bits(sign | 0x7FC0_0000 | (u32::from(frac) << 13))
            }
        }
        _ => f32::from_bits(sign | ((u32::from(exp) + (127 - 15)) << 23) | (u32::from(frac) << 13)),
    }
}

/// Unsigned mini-float (5-bit exponent bias 15, `M`-bit mantissa) used by `R11G11B10_FLOAT`.
#[inline]
fn ufloat_to_f32<const M: u32>(bits: u32) -> f32 {
    let mask = (1u32 << M) - 1;
    let exp = (bits >> M) & 0x1F;
    let frac = bits & mask;
    let shift = 23 - M;
    match exp {
        0 => {
            if frac == 0 {
                0.0
            } else {
                let mut f = frac;
                let mut e = 127u32 - 14;
                let lead = 1u32 << M;
                while (f & lead) == 0 {
                    f <<= 1;
                    e -= 1;
                }
                f &= mask;
                f32::from_bits((e << 23) | (f << shift))
            }
        }
        31 => {
            if frac == 0 {
                f32::INFINITY
            } else {
                f32::from_bits(0x7FC0_0000 | (frac << shift))
            }
        }
        _ => f32::from_bits(((exp + (127 - 15)) << 23) | (frac << shift)),
    }
}

#[inline]
fn unorm8(b: u8) -> u32 {
    (f32::from(b) / 255.0).to_bits()
}

#[inline]
fn snorm8(b: u8) -> u32 {
    (f32::from(b as i8) / 127.0).max(-1.0).to_bits()
}

#[inline]
fn unorm16(v: u16) -> u32 {
    (f32::from(v) / 65535.0).to_bits()
}

#[inline]
fn snorm16(v: u16) -> u32 {
    (f32::from(v as i16) / 32767.0).max(-1.0).to_bits()
}

/// Decode one vertex attribute from `bytes` into typeless DXBC `[u32; 4]` register words.
/// Float and normalized formats decode to `f32::to_bits()` with `(0.0, 0.0, 0.0, 1.0)`
/// defaults; integer formats decode to raw 32-bit signed/unsigned bits with `(0, 0, 0, 1u32)`
/// defaults. Returns `None` on unsupported formats or truncated slices.
pub fn decode_vertex_attr(fmt: VertexFormat, bytes: &[u8]) -> Option<[u32; 4]> {
    let f0 = 0.0f32.to_bits();
    let f1 = 1.0f32.to_bits();

    // MTLVertexFormat numeric values match `formats::vertex_format` and `vmmate-metal`.
    match fmt.0 {
        // --- 32-bit floats ---
        28 => Some([read_u32_le(bytes, 0)?, f0, f0, f1]), // FLOAT
        29 => Some([read_u32_le(bytes, 0)?, read_u32_le(bytes, 4)?, f0, f1]), // FLOAT2
        30 => Some([
            read_u32_le(bytes, 0)?,
            read_u32_le(bytes, 4)?,
            read_u32_le(bytes, 8)?,
            f1,
        ]), // FLOAT3
        31 => Some([
            read_u32_le(bytes, 0)?,
            read_u32_le(bytes, 4)?,
            read_u32_le(bytes, 8)?,
            read_u32_le(bytes, 12)?,
        ]), // FLOAT4

        // --- 16-bit floats ---
        53 => Some([f16_to_f32(read_u16_le(bytes, 0)?).to_bits(), f0, f0, f1]), // Half
        25 => Some([
            f16_to_f32(read_u16_le(bytes, 0)?).to_bits(),
            f16_to_f32(read_u16_le(bytes, 2)?).to_bits(),
            f0,
            f1,
        ]), // HALF2
        27 => Some([
            f16_to_f32(read_u16_le(bytes, 0)?).to_bits(),
            f16_to_f32(read_u16_le(bytes, 2)?).to_bits(),
            f16_to_f32(read_u16_le(bytes, 4)?).to_bits(),
            f16_to_f32(read_u16_le(bytes, 6)?).to_bits(),
        ]), // HALF4

        // --- Packed float / normalized ---
        41 => {
            // UInt1010102Normalized
            let w = read_u32_le(bytes, 0)?;
            let r = ((w & 0x3FF) as f32 / 1023.0).to_bits();
            let g = (((w >> 10) & 0x3FF) as f32 / 1023.0).to_bits();
            let b = (((w >> 20) & 0x3FF) as f32 / 1023.0).to_bits();
            let a = (((w >> 30) & 0x3) as f32 / 3.0).to_bits();
            Some([r, g, b, a])
        }
        54 => {
            // FloatRG11B10
            let w = read_u32_le(bytes, 0)?;
            let r = ufloat_to_f32::<6>(w & 0x7FF).to_bits();
            let g = ufloat_to_f32::<6>((w >> 11) & 0x7FF).to_bits();
            let b = ufloat_to_f32::<5>((w >> 22) & 0x3FF).to_bits();
            Some([r, g, b, f1])
        }

        // --- 8-bit normalized ---
        47 => Some([unorm8(*bytes.first()?), f0, f0, f1]), // UCharNormalized
        7 => Some([unorm8(*bytes.first()?), unorm8(*bytes.get(1)?), f0, f1]), // UChar2Normalized
        9 => Some([
            unorm8(*bytes.first()?),
            unorm8(*bytes.get(1)?),
            unorm8(*bytes.get(2)?),
            unorm8(*bytes.get(3)?),
        ]), // UCHAR4_NORMALIZED
        42 => Some([
            unorm8(*bytes.get(2)?),
            unorm8(*bytes.get(1)?),
            unorm8(*bytes.first()?),
            unorm8(*bytes.get(3)?),
        ]), // UCHAR4_NORMALIZED_BGRA
        48 => Some([snorm8(*bytes.first()?), f0, f0, f1]), // CharNormalized
        10 => Some([snorm8(*bytes.first()?), snorm8(*bytes.get(1)?), f0, f1]), // Char2Normalized
        12 => Some([
            snorm8(*bytes.first()?),
            snorm8(*bytes.get(1)?),
            snorm8(*bytes.get(2)?),
            snorm8(*bytes.get(3)?),
        ]), // Char4Normalized

        // --- 16-bit normalized ---
        51 => Some([unorm16(read_u16_le(bytes, 0)?), f0, f0, f1]), // UShortNormalized
        19 => Some([
            unorm16(read_u16_le(bytes, 0)?),
            unorm16(read_u16_le(bytes, 2)?),
            f0,
            f1,
        ]), // UShort2Normalized
        21 => Some([
            unorm16(read_u16_le(bytes, 0)?),
            unorm16(read_u16_le(bytes, 2)?),
            unorm16(read_u16_le(bytes, 4)?),
            unorm16(read_u16_le(bytes, 6)?),
        ]), // UShort4Normalized
        52 => Some([snorm16(read_u16_le(bytes, 0)?), f0, f0, f1]), // ShortNormalized
        22 => Some([
            snorm16(read_u16_le(bytes, 0)?),
            snorm16(read_u16_le(bytes, 2)?),
            f0,
            f1,
        ]), // Short2Normalized
        24 => Some([
            snorm16(read_u16_le(bytes, 0)?),
            snorm16(read_u16_le(bytes, 2)?),
            snorm16(read_u16_le(bytes, 4)?),
            snorm16(read_u16_le(bytes, 6)?),
        ]), // Short4Normalized

        // --- Raw unsigned integers (defaults: 0, 0, 0, 1u32) ---
        36 => Some([read_u32_le(bytes, 0)?, 0, 0, 1]), // UINT
        37 => Some([read_u32_le(bytes, 0)?, read_u32_le(bytes, 4)?, 0, 1]), // UInt2
        38 => Some([
            read_u32_le(bytes, 0)?,
            read_u32_le(bytes, 4)?,
            read_u32_le(bytes, 8)?,
            1,
        ]), // UInt3
        39 => Some([
            read_u32_le(bytes, 0)?,
            read_u32_le(bytes, 4)?,
            read_u32_le(bytes, 8)?,
            read_u32_le(bytes, 12)?,
        ]), // UINT4
        49 => Some([u32::from(read_u16_le(bytes, 0)?), 0, 0, 1]), // UShort
        13 => Some([
            u32::from(read_u16_le(bytes, 0)?),
            u32::from(read_u16_le(bytes, 2)?),
            0,
            1,
        ]), // UShort2
        15 => Some([
            u32::from(read_u16_le(bytes, 0)?),
            u32::from(read_u16_le(bytes, 2)?),
            u32::from(read_u16_le(bytes, 4)?),
            u32::from(read_u16_le(bytes, 6)?),
        ]), // UShort4
        45 => Some([u32::from(*bytes.first()?), 0, 0, 1]), // UChar
        1 => Some([u32::from(*bytes.first()?), u32::from(*bytes.get(1)?), 0, 1]), // UChar2
        3 => Some([
            u32::from(*bytes.first()?),
            u32::from(*bytes.get(1)?),
            u32::from(*bytes.get(2)?),
            u32::from(*bytes.get(3)?),
        ]), // UChar4

        // --- Raw signed integers (sign-extended to i32 as u32; defaults: 0, 0, 0, 1u32) ---
        32 => Some([read_u32_le(bytes, 0)?, 0, 0, 1]), // Int
        33 => Some([read_u32_le(bytes, 0)?, read_u32_le(bytes, 4)?, 0, 1]), // Int2
        34 => Some([
            read_u32_le(bytes, 0)?,
            read_u32_le(bytes, 4)?,
            read_u32_le(bytes, 8)?,
            1,
        ]), // Int3
        35 => Some([
            read_u32_le(bytes, 0)?,
            read_u32_le(bytes, 4)?,
            read_u32_le(bytes, 8)?,
            read_u32_le(bytes, 12)?,
        ]), // INT4
        50 => Some([i32::from(read_u16_le(bytes, 0)? as i16) as u32, 0, 0, 1]), // Short
        16 => Some([
            i32::from(read_u16_le(bytes, 0)? as i16) as u32,
            i32::from(read_u16_le(bytes, 2)? as i16) as u32,
            0,
            1,
        ]), // SHORT2
        18 => Some([
            i32::from(read_u16_le(bytes, 0)? as i16) as u32,
            i32::from(read_u16_le(bytes, 2)? as i16) as u32,
            i32::from(read_u16_le(bytes, 4)? as i16) as u32,
            i32::from(read_u16_le(bytes, 6)? as i16) as u32,
        ]), // Short4
        46 => Some([i32::from(*bytes.first()? as i8) as u32, 0, 0, 1]), // Char
        4 => Some([
            i32::from(*bytes.first()? as i8) as u32,
            i32::from(*bytes.get(1)? as i8) as u32,
            0,
            1,
        ]), // Char2
        6 => Some([
            i32::from(*bytes.first()? as i8) as u32,
            i32::from(*bytes.get(1)? as i8) as u32,
            i32::from(*bytes.get(2)? as i8) as u32,
            i32::from(*bytes.get(3)? as i8) as u32,
        ]), // Char4

        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Watertight screen-coverage geometry prover
// ---------------------------------------------------------------------------

/// Rasterizer and pass geometry parameters for [`triangles_cover_rect`].
#[derive(Clone, Copy, Debug)]
pub struct CoverRectParams {
    pub strip: bool,
    pub strip_cuts: u8,
    /// Viewport `(x, y, width, height)` in framebuffer pixels (default `(0, 0, W, H)`).
    pub viewport: (f32, f32, f32, f32),
    /// Render-pass target `(width, height)` in pixels.
    pub target: (u32, u32),
    /// Attachment sample count (`1`, `2`, `4`, `8`).
    pub samples: u32,
    pub cull: CullMode,
    pub winding: Winding,
    pub depth_clip: DepthClip,
    /// True when a depth attachment is bound with non-zero depth bias.
    pub strict_z: bool,
}

#[derive(Clone, Copy)]
struct ScreenVert {
    bits: [u32; 4],
    sx: f64,
    sy: f64,
    /// Additional screen-space perturbation radius (in pixels) propagated from CPU-vs-GPU
    /// clip-space FP evaluation uncertainty (`|gpu - cpu|` from `dp*`, `mad`, `add`, etc.;
    /// 880 M2, RP2 C1).
    extra_eps: f64,
    /// Input-identity class (`0..6`): two vertices share an `origin` iff their VS inputs
    /// (used VB attributes + `SV_VertexID` when read) are identical, guaranteeing identical
    /// GPU shader evaluation on a shared quad diagonal even when `extra_eps > 0`.
    origin: u8,
}

#[inline]
fn clip_bits_eq(a: [u32; 4], b: [u32; 4]) -> bool {
    a == b
}

/// Perturbation radius `eps` (in pixels) covering Metal's 1/256 subpixel vertex snapping
/// (`<= 1/512 px`), worst-case `f32` perspective-divide and viewport-transform rounding
/// (including `vx + ... * vw` cancellation error proportional to `vp_scale`), plus any
/// CPU-vs-Metal clip-space FP uncertainty propagated into screen space (`extra_eps`; 880 M2).
#[inline]
fn vertex_eps(p0: ScreenVert, p1: ScreenVert, vp_scale: f64) -> f64 {
    let m = p0
        .sx
        .abs()
        .max(p0.sy.abs())
        .max(p1.sx.abs())
        .max(p1.sy.abs())
        .max(vp_scale);
    (1.0 / 128.0) + m * 1e-6 + p0.extra_eps.max(p1.extra_eps)
}

/// True iff `c` lies strictly to the right (CW interior in Y-down screen space) of directed
/// edge `p0 -> p1` for EVERY vertex perturbation `|dx|, |dy| <= eps` of `p0` and `p1`.
///
/// Algebraically: `cross(p1 - p0, c - p0) == cross(p0 - c, p1 - c) = u x v`, and
/// `|(u + d0) x (v + d1) - (u x v)| <= eps * (|u.x| + |u.y| + |v.x| + |v.y|) + 2 * eps^2`.
#[inline]
fn edge_strictly_inside(p0: ScreenVert, p1: ScreenVert, c: (f64, f64), vp_scale: f64) -> bool {
    let eps = vertex_eps(p0, p1, vp_scale);
    let ux = p0.sx - c.0;
    let uy = p0.sy - c.1;
    let vx = p1.sx - c.0;
    let vy = p1.sy - c.1;
    let cross = ux * vy - uy * vx;
    let err = eps * (ux.abs() + uy.abs() + vx.abs() + vy.abs()) + 2.0 * eps * eps;
    cross > err
}

/// Signed 2x area `(p1 - p0) x (p2 - p0)` in Y-down screen space, together with an
/// interval-arithmetic upper bound on how much it can change when all 3 vertices move
/// independently by up to `±eps` in X and Y.
#[inline]
fn signed_area2_and_err(a: ScreenVert, b: ScreenVert, c: ScreenVert, vp_scale: f64) -> (f64, f64) {
    let eps = vertex_eps(a, b, vp_scale).max(vertex_eps(b, c, vp_scale));
    // (b - a) x (c - a) == (a - c) x (b - c)
    let ux = a.sx - c.sx;
    let uy = a.sy - c.sy;
    let vx = b.sx - c.sx;
    let vy = b.sy - c.sy;
    let area2 = ux * vy - uy * vx;
    let err = 2.0 * eps * (ux.abs() + uy.abs() + vx.abs() + vy.abs()) + 8.0 * eps * eps;
    (area2, err)
}

#[inline]
fn convex_polygon_covers_corners(
    edges: &[(ScreenVert, ScreenVert)],
    corners: &[(f64, f64); 4],
    vp_scale: f64,
) -> bool {
    for &c in corners {
        for &(p0, p1) in edges {
            if !edge_strictly_inside(p0, p1, c, vp_scale) {
                return false;
            }
        }
    }
    true
}

/// Conservative watertight proof that `clip_verts` (3..=6 clip-space `[x, y, z, w]`
/// vertices) cover every pixel centre (or every MSAA sample position when `samples > 1`)
/// of `target` under `params`, with zero cracks and zero clipping (assuming bit-exact
/// vertex positions; see [`triangles_cover_rect_with_err`] for FP error bounds).
#[cfg(test)]
pub fn triangles_cover_rect(clip_verts: &[[f32; 4]], params: &CoverRectParams) -> bool {
    let zero_errs = [[0.0f64; 4]; 6];
    let origins = [0u8, 1, 2, 3, 4, 5];
    let n = clip_verts.len().min(6);
    triangles_cover_rect_with_err(clip_verts, &zero_errs[..n], &origins[..n], params)
}

/// [`triangles_cover_rect`] with per-vertex clip-space FP uncertainty bounds `clip_errs`
/// (`|gpu - cpu|` per `[x, y, z, w]` lane from `PosProgram::eval_vertex_with_err`) and
/// vertex input-identity classes `origins` (880 M2, RP2 C1, RP2 H4).
pub fn triangles_cover_rect_with_err(
    clip_verts: &[[f32; 4]],
    clip_errs: &[[f64; 4]],
    origins: &[u8],
    params: &CoverRectParams,
) -> bool {
    if !(3..=6).contains(&clip_verts.len())
        || clip_errs.len() != clip_verts.len()
        || origins.len() != clip_verts.len()
    {
        return false;
    }
    let (tw, th) = params.target;
    if tw == 0 || th == 0 {
        return false;
    }
    if !matches!(params.samples, 1 | 2 | 4 | 8) {
        return false;
    }
    let (vx, vy, vw, vh) = params.viewport;
    if !vx.is_finite() || !vy.is_finite() || !vw.is_finite() || !vh.is_finite() {
        return false;
    }
    let (vx, vy, vw, vh) = (f64::from(vx), f64::from(vy), f64::from(vw), f64::from(vh));
    let (tw_f, th_f) = (f64::from(tw), f64::from(th));
    // Viewport must be positive-sized, bounded, and cover the entire [0, tw] x [0, th] target
    // so hardware viewport clipping cannot clip any sample of the attachment.
    if vw <= 0.0
        || vh <= 0.0
        || vx.abs() > 1e6
        || vy.abs() > 1e6
        || vw > 1e6
        || vh > 1e6
        || vx > 0.0
        || vy > 0.0
        || (vx + vw) < tw_f
        || (vy + vh) < th_f
    {
        return false;
    }
    let vp_scale = vx.abs().max(vy.abs()).max(vw).max(vh);

    // Transform clip-space vertex -> Y-down screen-space vertex, rejecting NaN/Inf, w <= 0,
    // Z-clip violation (accounting for FP error bounds), or extreme screen coordinates.
    let project = |v: [f32; 4], err: [f64; 4], origin: u8| -> Option<ScreenVert> {
        if !v.iter().all(|f| f.is_finite()) || !err.iter().all(|e| e.is_finite() && *e >= 0.0) {
            return None;
        }
        let w = f64::from(v[3]);
        let w_min = w - err[3];
        if v[3] < 1e-6 || w_min < 1e-6 {
            return None;
        }
        let inv_w_f32 = 1.0f32 / v[3];
        if !inv_w_f32.is_finite()
            || !(v[0] * inv_w_f32).is_finite()
            || !(v[1] * inv_w_f32).is_finite()
            || !(v[2] * inv_w_f32).is_finite()
        {
            return None;
        }
        if params.depth_clip == DepthClip::Clip {
            let z = f64::from(v[2]);
            let z_lo = z - err[2];
            let z_hi = z + err[2];
            if err[2] > 0.0 || err[3] > 0.0 {
                // Nonzero FP uncertainty: require strict interior margin so Metal FMA/dot
                // divergence cannot push z < 0 or z > w (RP2 C1).
                if z_lo <= 0.0 || z_hi >= w_min {
                    return None;
                }
            } else if z < 0.0 || z > w {
                return None;
            }
            if params.strict_z {
                let ndc_z_lo = z_lo / (w + err[3]);
                let ndc_z_hi = z_hi / w_min;
                if ndc_z_lo <= 1e-4 || ndc_z_hi >= 1.0 - 1e-4 {
                    return None;
                }
            }
        }
        let inv_w = 1.0 / w;
        let ndc_x = f64::from(v[0]) * inv_w;
        let ndc_y = f64::from(v[1]) * inv_w;
        let sx = vx + (ndc_x * 0.5 + 0.5) * vw;
        let sy = vy + (0.5 - ndc_y * 0.5) * vh;
        let extra_sx = 0.5 * vw * (err[0] + ndc_x.abs() * err[3]) / w_min;
        let extra_sy = 0.5 * vh * (err[1] + ndc_y.abs() * err[3]) / w_min;
        let extra_eps = extra_sx.max(extra_sy);
        if !sx.is_finite()
            || !sy.is_finite()
            || !extra_eps.is_finite()
            || sx.abs() > 1e6
            || sy.abs() > 1e6
        {
            return None;
        }
        Some(ScreenVert {
            bits: [
                v[0].to_bits(),
                v[1].to_bits(),
                v[2].to_bits(),
                v[3].to_bits(),
            ],
            sx,
            sy,
            extra_eps,
            origin,
        })
    };

    // Assemble primitives (at most 4 triangles for 6-vertex strip, 2 for 6-vertex list).
    // D3D11/Metal reset strip winding parity to even after every primitive-restart cut.
    let mut raw_tris = [(0usize, 0usize, 0usize); 4];
    let mut n_raw = 0usize;
    if params.strip {
        let mut run_len = 0usize;
        for idx in 0..clip_verts.len() {
            if (params.strip_cuts & (1u8 << idx)) != 0 {
                run_len = 0;
                continue;
            }
            run_len += 1;
            if run_len >= 3 {
                let tri = if (run_len - 3).is_multiple_of(2) {
                    (idx - 2, idx - 1, idx)
                } else {
                    (idx - 1, idx - 2, idx)
                };
                raw_tris[n_raw] = tri;
                n_raw += 1;
            }
        }
    } else {
        for k in 0..(clip_verts.len() / 3) {
            raw_tris[n_raw] = (3 * k, 3 * k + 1, 3 * k + 2);
            n_raw += 1;
        }
    }

    // Filter to unclipped, non-degenerate, non-culled triangles normalized to CW orientation
    // (positive signed area in Y-down screen space) with guaranteed sign stability under ±eps.
    let mut live: [[ScreenVert; 3]; 4] = [[ScreenVert {
        bits: [0; 4],
        sx: 0.0,
        sy: 0.0,
        extra_eps: 0.0,
        origin: 0,
    }; 3]; 4];
    let mut n_live = 0usize;

    for &(ia, ib, ic) in &raw_tris[..n_raw] {
        let (Some(a), Some(b), Some(c)) = (
            project(clip_verts[ia], clip_errs[ia], origins[ia]),
            project(clip_verts[ib], clip_errs[ib], origins[ib]),
            project(clip_verts[ic], clip_errs[ic], origins[ic]),
        ) else {
            continue;
        };
        let (area2, err) = signed_area2_and_err(a, b, c, vp_scale);
        if area2.abs() <= err {
            // Degenerate or close enough that subpixel snapping could flip winding/cull.
            continue;
        }
        let is_front = match params.winding {
            Winding::Clockwise => area2 > 0.0,
            Winding::CounterClockwise => area2 < 0.0,
        };
        let keep = match params.cull {
            CullMode::None => true,
            CullMode::Back => is_front,
            CullMode::Front => !is_front,
        };
        if !keep {
            continue;
        }
        live[n_live] = if area2 > 0.0 { [a, b, c] } else { [a, c, b] };
        n_live += 1;
    }

    if n_live == 0 {
        return false;
    }

    // Sample-position bounding box S of all rasterized sample points in [0, tw] x [0, th]:
    // - 1x: pixel centres live in [0.5, tw - 0.5] x [0.5, th - 0.5]
    // - MSAA (2x/4x/8x): standard Metal/D3D11 sample positions live in
    //   [1/16, tw - 1/16] x [1/16, th - 1/16] = [0.0625, tw - 0.0625] x [0.0625, th - 0.0625].
    // Each corner is checked with `edge_strictly_inside` (interval-arithmetic ±eps margin).
    let inset = if params.samples == 1 { 0.5 } else { 0.0625 };
    let x0 = inset;
    let y0 = inset;
    let x1 = tw_f - inset;
    let y1 = th_f - inset;
    let corners = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)];

    // Fast path: any single surviving triangle strictly covers S.
    for t in &live[..n_live] {
        let edges = [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])];
        if convex_polygon_covers_corners(&edges, &corners, vp_scale) {
            return true;
        }
    }

    // Two-triangle watertight quad path: find two surviving triangles sharing a bit-exact
    // clip-space diagonal in opposite CW directions (`d0 -> d1` in t0, `d1 -> d0` in t1)
    // whose union `(d0, o1, d1, o0)` is strictly convex under ±eps and strictly contains S.
    // Require ALL FOUR vertices (`d0, d1, o0, o1`) within Apple Silicon's guard band
    // (±16384 px) so hardware X/Y clipping cannot clip either triangle and re-interpolate
    // `d0 -> d1` asymmetrically (RP2 H4).
    let in_guard_band = |v: ScreenVert| v.sx.abs() <= 16384.0 && v.sy.abs() <= 16384.0;
    let shared_vert_eq = |u: ScreenVert, v: ScreenVert| {
        clip_bits_eq(u.bits, v.bits)
            && ((u.extra_eps == 0.0 && v.extra_eps == 0.0) || u.origin == v.origin)
    };
    for a_idx in 0..n_live {
        for b_idx in (a_idx + 1)..n_live {
            let t0 = live[a_idx];
            let t1 = live[b_idx];
            for i in 0..3 {
                let d0 = t0[i];
                let d1 = t0[(i + 1) % 3];
                let o0 = t0[(i + 2) % 3];
                if !in_guard_band(d0) || !in_guard_band(d1) || !in_guard_band(o0) {
                    continue;
                }
                for j in 0..3 {
                    let t1_d1 = t1[j];
                    let t1_d0 = t1[(j + 1) % 3];
                    if shared_vert_eq(d0, t1_d0) && shared_vert_eq(d1, t1_d1) {
                        let o1 = t1[(j + 2) % 3];
                        if !in_guard_band(o1) {
                            continue;
                        }
                        // Both triangles already proved positive CW area > err(2*eps).
                        // Verify strict convexity at diagonal endpoints `d0` and `d1` too so
                        // `t0 U t1` equals the 4-gon `(d0, o1, d1, o0)` under all ±eps snaps.
                        let (turn_d0, err_d0) = signed_area2_and_err(o0, d0, o1, vp_scale);
                        let (turn_d1, err_d1) = signed_area2_and_err(o1, d1, o0, vp_scale);
                        if turn_d0 > err_d0 && turn_d1 > err_d1 {
                            let edges = [(d0, o1), (o1, d1), (d1, o0), (o0, d0)];
                            if convex_polygon_covers_corners(&edges, &corners, vp_scale) {
                                return true;
                            }
                        }
                    }
                }
            }
        }
    }

    false
}

// ---------------------------------------------------------------------------
// Exhaustive deferred-pass command whitelists (zero wildcards)
// ---------------------------------------------------------------------------

/// Exhaustive whitelist: true iff core `cmd` cannot observe a deferred `Load::Clear` on an
/// unopened pass's texture attachments (or is `Draw`/`DrawIndexed`/`EndPass`, which handle
/// pass opening directly).
pub fn core_may_defer_pass(cmd: &Cmd<'_>, is_buffer: impl Fn(u32) -> bool) -> bool {
    match *cmd {
        Cmd::CreateBuffer { .. }
        | Cmd::CreateShader { .. }
        | Cmd::CreateInputLayout { .. }
        | Cmd::CreateBlendState { .. }
        | Cmd::CreateRasterizerState { .. }
        | Cmd::CreateDepthStencilState { .. }
        | Cmd::CreateSampler { .. }
        | Cmd::EndPass
        | Cmd::SetState { .. }
        | Cmd::SetDynamic { .. }
        | Cmd::SetVertexBuffers { .. }
        | Cmd::SetIndexBuffer { .. }
        | Cmd::SetConstantBuffer { .. }
        | Cmd::SetConstantBytes { .. }
        | Cmd::SetShaderResources { .. }
        | Cmd::SetSamplers { .. }
        | Cmd::SetViewports { .. }
        | Cmd::SetScissors { .. }
        | Cmd::Draw { .. }
        | Cmd::DrawIndexed { .. } => true,

        Cmd::UpdateSubresource { id, .. } => is_buffer(id),

        // CreateTexture2D (init blit / heap aliasing) and CreateView (upgrade_texture blit)
        // can emit GPU blits or observe texture state -> flush deferred clears.
        Cmd::CreateTexture2D { .. }
        | Cmd::CreateView { .. }
        | Cmd::Destroy { .. }
        | Cmd::BeginPass { .. }
        | Cmd::ClearRenderTargetView { .. }
        | Cmd::ClearDepthStencilView { .. }
        | Cmd::Present { .. }
        | Cmd::Fence { .. } => false,
    }
}

/// Exhaustive whitelist: true iff extended `cmd` cannot observe a deferred `Load::Clear` on
/// an unopened pass's texture attachments.
pub fn ext_may_defer_pass(cmd: &Ext<'_>) -> bool {
    match *cmd {
        Ext::CreateStreamOutput { .. }
        | Ext::CreateHeap { .. }
        | Ext::Place { .. }
        | Ext::ViewSwizzle { .. }
        | Ext::TilePool { .. }
        | Ext::ReserveTexture { .. }
        | Ext::SetGeometryShader { .. }
        | Ext::SetTessShaders { .. }
        | Ext::SetStreamOutputTargets { .. }
        | Ext::SetStreamOutputTargets12 { .. }
        | Ext::BufferMemory { .. }
        | Ext::CbSlab { .. }
        | Ext::PrewarmPipeline { .. }
        | Ext::PrewarmCompute { .. }
        | Ext::ResolveHint { .. }
        | Ext::DepthBounds { .. }
        | Ext::VertexBufferSizes { .. }
        | Ext::UavCounter { .. }
        | Ext::DescriptorHeap { .. }
        | Ext::HeapWrite { .. }
        | Ext::HeapTables { .. }
        | Ext::IndirectCount { .. }
        | Ext::BufferVa { .. }
        | Ext::IndirectCall { .. }
        | Ext::IndirectCallEnd => true,

        Ext::SetUnorderedAccessViews { stage, .. } => matches!(stage, ShaderStage::Pixel),

        Ext::Occlusion(occ) => matches!(
            occ,
            Occlusion::Cells { .. } | Occlusion::Begin { .. } | Occlusion::End { .. }
        ),

        // CreateTexture1D/3D (init blit / aliasing) and CreateUnorderedAccessView
        // (upgrade_texture blit) flush deferred clears alongside all transfers/compute/etc.
        Ext::CreateTexture1D { .. }
        | Ext::CreateTexture3D { .. }
        | Ext::CreateUnorderedAccessView { .. }
        | Ext::CopyResource { .. }
        | Ext::CopySubresourceRegion { .. }
        | Ext::ResolveSubresource { .. }
        | Ext::GenerateMips { .. }
        | Ext::Readback { .. }
        | Ext::ReadbackMemory { .. }
        | Ext::CopyBufferToTexture { .. }
        | Ext::CopyStructureCount { .. }
        | Ext::ReadStreamOutputStatistics { .. }
        | Ext::StreamOutputQuery { .. }
        | Ext::ResolveStreamOutputQueries { .. }
        | Ext::PresentRegion { .. }
        | Ext::GammaRamp { .. }
        | Ext::HdrOutput { .. }
        | Ext::SetComputeShader { .. }
        | Ext::Dispatch { .. }
        | Ext::DispatchIndirect { .. }
        | Ext::ClearUnorderedAccessView { .. }
        | Ext::DispatchMesh { .. }
        | Ext::DrawAuto
        | Ext::DrawIndirect { .. }
        | Ext::DrawIndexedIndirect { .. }
        | Ext::Discard { .. }
        | Ext::Upscale { .. }
        | Ext::ImportSurface { .. }
        | Ext::ShareTexture { .. }
        | Ext::OpenSharedTexture { .. }
        | Ext::TileMappings { .. }
        | Ext::Timestamp { .. }
        | Ext::ShaderReplay
        | Ext::QueueLane { .. }
        | Ext::LaneSignal { .. }
        | Ext::LaneWait { .. }
        | Ext::ListClosed { .. }
        | Ext::Execute12 { .. }
        | Ext::AllocReset { .. }
        | Ext::RootSig12 { .. }
        | Ext::Pso12 { .. }
        | Ext::Va12 { .. }
        | Ext::PersistPass { .. } => false,
    }
}

// ---------------------------------------------------------------------------
// Pure lifecycle & per-slot gating helpers (also directly unit-tested)
// ---------------------------------------------------------------------------

/// Whether a pass should defer `open_pass()` until its first draw for G-COVER.
#[inline]
pub(crate) fn cover_lazy_decision(
    cover_on: bool,
    tbdr_on: bool,
    dumping: bool,
    cover_load_mask: u8,
) -> bool {
    cover_on && tbdr_on && !dumping && cover_load_mask != 0
}

/// Restores colour load actions for a P8 `RetryTrimmed` attempt so that NO G-COVER-upgraded
/// `Load::DontCare` slot ever carries over into a retried pass (`cover_mask` bits return to
/// `Load::Load`; trimmed slots `keep_len..orig_count` become `Load::DontCare`; kept slots keep
/// their original action; unused slots `orig_count..COLOR_SLOTS` stay `Load::Load`, matching
/// `58e1bde019` identically when `cover_mask == 0`).
pub(crate) fn restore_retry_loads(
    loads: &[Load; COLOR_SLOTS],
    cover_mask: u8,
    keep_len: usize,
    orig_count: usize,
) -> [Load; COLOR_SLOTS] {
    let mut out = [Load::Load; COLOR_SLOTS];
    let keep = keep_len.min(COLOR_SLOTS);
    let end = orig_count.min(COLOR_SLOTS);
    for slot in &mut out[keep..end] {
        *slot = Load::DontCare;
    }
    for i in 0..keep {
        out[i] = if (cover_mask & (1u8 << i)) != 0 {
            Load::Load
        } else {
            loads[i]
        };
    }
    out
}

/// Per-slot colour eligibility filter for G-COVER. Returns the non-zero bitmask of colour
/// slots in `cover_load_mask` that are unconditionally overwritten on every channel by the
/// pixel shader and blend/write-mask state, or the dominant [`CoverReject`] reason.
pub(crate) fn select_cover_slots(
    cover_load_mask: u8,
    ps_color_outputs: u8,
    alpha_to_coverage: bool,
    sample_mask: u32,
    sample_bits: u32,
    targets: &[AttachmentBlend; COLOR_SLOTS],
    formats: &[Option<PixelFormat>; COLOR_SLOTS],
) -> Result<u8, CoverReject> {
    if alpha_to_coverage || (sample_mask & sample_bits) != sample_bits {
        return Err(CoverReject::PsDiscardOrCov);
    }
    let mut candidate_slots = 0u8;
    let mut saw_blend = false;
    let mut saw_mask = false;
    let mut saw_unwritten = false;
    for i in 0..COLOR_SLOTS {
        let bit = 1u8 << i;
        if (cover_load_mask & bit) == 0 {
            continue;
        }
        if (ps_color_outputs & bit) == 0 {
            saw_unwritten = true;
            continue;
        }
        let ab = targets[i];
        // Reject all enabled blending (including dual-source blending, which requires blend
        // enabled and reads `o1`/dst; if a future optimization admits dst-ignoring blend
        // factors, dual-source `Src1*` factors must still be rejected unless `o1` is proved
        // written; 880 N2).
        if ab.blend.is_some() {
            saw_blend = true;
            continue;
        }
        let Some(fmt) = formats[i] else {
            continue;
        };
        if !write_mask_covers_format(ab, fmt) {
            saw_mask = true;
            continue;
        }
        candidate_slots |= bit;
    }
    if candidate_slots != 0 {
        Ok(candidate_slots)
    } else if saw_blend {
        Err(CoverReject::Blend)
    } else if saw_mask {
        Err(CoverReject::WriteMask)
    } else if saw_unwritten {
        Err(CoverReject::PsUnwritten)
    } else {
        Err(CoverReject::Other)
    }
}

// ---------------------------------------------------------------------------
// Executor integration
// ---------------------------------------------------------------------------

impl Executor {
    /// True iff `BeginPass` should defer `open_pass()` until the first draw for G-COVER.
    pub(crate) fn cover_lazy(&self, pass: &Pass) -> bool {
        cover_lazy_decision(
            self.tbdr.cover_on(),
            self.tbdr.on(),
            self.dumping(),
            pass.cover_load_mask,
        )
    }

    /// Evaluates whether the pass's first draw mathematically proves unconditional
    /// full-screen overwrite of one or more `Load::Load` colour attachments.
    ///
    /// - In `CoverMode::On` (when the pass has not yet opened): upgrades proved slots in
    ///   `pass.loads` to `Load::DontCare`, records `pass.cover_applied_mask` +
    ///   `pass.cover_pending`, and lets `open_pass()` commit the stats on `Ok(())` or
    ///   restore `Load::Load` on P8 failure/retry.
    /// - In `CoverMode::Log`: runs the exact same proof and records stats without altering
    ///   `pass.loads`.
    pub(crate) fn eval_first_draw_cover(
        &mut self,
        op: u16,
        range: Range,
        instances: (u32, u32),
        base_vertex: i32,
    ) {
        let Some(pass) = self.pass.as_mut() else {
            return;
        };
        if pass.first_draw_checked || pass.cover_load_mask == 0 {
            return;
        }
        pass.first_draw_checked = true;
        let cover_load_mask = std::mem::take(&mut pass.cover_load_mask);
        let pass_w = pass.width;
        let pass_h = pass.height;
        let samples = pass.samples;
        let sample_bits = pass.sample_bits();
        let has_depth = pass.depth.is_some();
        let formats = pass.formats;
        let pass_opened = pass.opened;
        let mut slot_bytes = [0u64; COLOR_SLOTS];
        for (i, dst) in slot_bytes
            .iter_mut()
            .enumerate()
            .take(pass.count.min(COLOR_SLOTS))
        {
            if let Some(t) = &pass.targets[i] {
                *dst = crate::tbdr::att_bytes(t, (pass_w, pass_h), pass.layers[i]);
            }
        }
        let enc_open = self.encoder_open();

        macro_rules! reject {
            ($why:expr) => {{
                self.tbdr.record_cover_rejected($why);
                return;
            }};
        }

        let (Some(st), Some(pipe)) = (self.bind.state.as_ref(), self.bind.pipeline.as_ref()) else {
            reject!(CoverReject::Other);
        };

        // Stage 1: O(1) pipeline, rasterizer, depth/stencil, PS, and blend/mask gates.
        if self.bind.gs.is_some()
            || self.bind.so.is_some()
            || self.bind.tess.is_some()
            || pipe.mesh.is_some()
            || pipe.tess.is_some()
            || self.indirect.args.is_some()
            || instances.1 != 1
        {
            reject!(CoverReject::PipelineStageOrInstanced);
        }

        let strip = match st.primitive {
            Primitive::Triangle => false,
            Primitive::TriangleStrip => true,
            _ => reject!(CoverReject::VertexCountOrTopology),
        };
        let count = match range {
            Range::Vertices { count, .. } | Range::Indexed { count, .. } => count,
        };
        if !(3..=6).contains(&count) {
            reject!(CoverReject::VertexCountOrTopology);
        }
        if st.vs.writes_viewport || st.vs.writes_layer {
            reject!(CoverReject::VsUnprovable);
        }
        if st.raster.fill != FillMode::Fill {
            reject!(CoverReject::Other);
        }

        let vp = match self.bind.viewport.as_ref() {
            None => (0.0, 0.0, pass_w as f32, pass_h as f32),
            Some(v) => {
                // Metal requires viewport depth bounds within [0.0, 1.0] (also rejects NaN/Inf;
                // RP2 L2).
                if !(0.0..=1.0).contains(&v.min_depth) || !(0.0..=1.0).contains(&v.max_depth) {
                    reject!(CoverReject::ScissorOrViewport);
                }
                (v.x, v.y, v.width, v.height)
            }
        };
        if !vp.0.is_finite()
            || !vp.1.is_finite()
            || !vp.2.is_finite()
            || !vp.3.is_finite()
            || vp.2 <= 0.0
            || vp.3 <= 0.0
            || f64::from(vp.0) > 0.0
            || f64::from(vp.1) > 0.0
            || f64::from(vp.0) + f64::from(vp.2) < f64::from(pass_w)
            || f64::from(vp.1) + f64::from(vp.3) < f64::from(pass_h)
        {
            reject!(CoverReject::ScissorOrViewport);
        }

        if st.raster.scissor {
            let Some(r) = self.bind.scissor.as_ref() else {
                reject!(CoverReject::ScissorOrViewport);
            };
            if crate::bind::clamp_rect(r, pass_w, pass_h) != (0, 0, pass_w, pass_h) {
                reject!(CoverReject::ScissorOrViewport);
            }
        }

        if has_depth {
            let dsd = st.depth_stencil.desc();
            if dsd.depth_compare != CompareFunction::Always
                || dsd.stencil.as_ref().is_some_and(|s| {
                    s.front.compare != CompareFunction::Always
                        || s.back.compare != CompareFunction::Always
                })
                || self.bind.depth_bounds_on()
            {
                reject!(CoverReject::DepthStencil);
            }
        }

        let Some(ps) = st.ps.as_ref() else {
            reject!(CoverReject::PsUnwritten);
        };
        let ShaderCover::Pixel(pm) = *ps.cover() else {
            reject!(CoverReject::PsDiscardOrCov);
        };
        if !pm.is_unconditional() {
            reject!(CoverReject::PsDiscardOrCov);
        }

        let candidate_slots = match select_cover_slots(
            cover_load_mask,
            ps.color_outputs,
            st.blend.alpha_to_coverage,
            st.sample_mask,
            sample_bits,
            &st.blend.targets,
            &formats,
        ) {
            Ok(mask) => mask,
            Err(why) => reject!(why),
        };

        // Guarantee `Bindings::prepare()` will not error or scissor-out after `open_pass()`.
        if !self
            .bind
            .can_prepare_cover(op, (pass_w, pass_h), range, instances, self.completed)
        {
            reject!(CoverReject::BufferUnavailable);
        }

        // Stage 2: Resolve vertex ids + VB fetch indices and evaluate clip-space positions.
        let n = count as usize;
        let mut sv_ids = [0u32; 6];
        let mut vb_ids = [0u64; 6];
        let mut strip_cuts = 0u8;

        match range {
            Range::Vertices { start, .. } => {
                for i in 0..n {
                    // D3D11 SV_VertexID is 0-based (excludes StartVertexLocation; io.rs:149).
                    sv_ids[i] = i as u32;
                    vb_ids[i] = u64::from(start) + i as u64;
                }
            }
            Range::Indexed {
                start,
                base_vertex: range_bv,
                ..
            } => {
                let bv = i64::from(range_bv);
                debug_assert_eq!(range_bv, base_vertex);
                let Some(ib) = self.bind.ib.as_ref() else {
                    reject!(CoverReject::BufferUnavailable);
                };
                // Reject `external` producer-written rings (data race + TOCTOU; RP2 H5).
                if ib.buffer.external || ib.buffer.last_gpu_write_for_read() > self.completed {
                    reject!(CoverReject::BufferUnavailable);
                }
                let idx_size = u64::from(ib.size);
                let Some(off) =
                    u64::from(ib.offset).checked_add(u64::from(start).saturating_mul(idx_size))
                else {
                    reject!(CoverReject::BufferUnavailable);
                };
                let Some(end) = off.checked_add((n as u64).saturating_mul(idx_size)) else {
                    reject!(CoverReject::BufferUnavailable);
                };
                if end > ib.buffer.len {
                    reject!(CoverReject::BufferUnavailable);
                }
                let slice_len = (end - off) as usize;
                if slice_len > 24 {
                    reject!(CoverReject::BufferUnavailable);
                }
                let mut ib_local = [0u8; 24];
                // SAFETY: `off..end <= ib.buffer.len`, `slice_len <= 24`, live shared-storage
                // MTLBuffer with `last_gpu_write_for_read() <= self.completed`. Copying only
                // the draw's exact index span avoids aliasing concurrently-written ranges of
                // `BufferMemory` (`external`) upload rings.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        ib.buffer.buffer.contents().add(off as usize),
                        ib_local.as_mut_ptr(),
                        slice_len,
                    );
                }
                let cut_val = if ib.size == 2 {
                    u32::from(u16::MAX)
                } else {
                    u32::MAX
                };
                for i in 0..n {
                    let at = i * (ib.size as usize);
                    let raw = if ib.size == 2 {
                        u32::from(u16::from_le_bytes([ib_local[at], ib_local[at + 1]]))
                    } else if ib.size == 4 {
                        u32::from_le_bytes([
                            ib_local[at],
                            ib_local[at + 1],
                            ib_local[at + 2],
                            ib_local[at + 3],
                        ])
                    } else {
                        reject!(CoverReject::BufferUnavailable);
                    };
                    if strip && raw == cut_val {
                        strip_cuts |= 1u8 << i;
                    } else {
                        // D3D11 SV_VertexID is the raw index (excludes BaseVertexLocation).
                        sv_ids[i] = raw;
                        let v = i64::from(raw) + bv;
                        if v < 0 {
                            reject!(CoverReject::BufferUnavailable);
                        }
                        vb_ids[i] = v as u64;
                    }
                }
            }
        }

        let mut clip_verts = [[0.0f32; 4]; 6];
        let mut clip_errs = [[0.0f64; 4]; 6];
        let mut origins = [0u8, 1, 2, 3, 4, 5];
        let is_static = match st.vs.cover() {
            ShaderCover::Vertex(VsCover::Static(sv)) => {
                for i in 0..n {
                    if (strip_cuts & (1u8 << i)) != 0 {
                        continue;
                    }
                    let vid = sv_ids[i] as usize;
                    let Some(p) = sv.pos.get(vid).copied().flatten() else {
                        reject!(CoverReject::VsUnprovable);
                    };
                    clip_verts[i] = p;
                    clip_errs[i] = sv.err[vid];
                    origins[i] = vid as u8;
                }
                true
            }
            ShaderCover::Vertex(VsCover::Eval(prog)) => {
                // Single-read snapshot of all vertex attributes needed by `prog.used_inputs`.
                let mut vert_inputs = [[[0u32; 4]; MAX_INPUTS]; 6];
                if prog.used_inputs != 0 {
                    let Some(layout) = st.layout.as_ref() else {
                        reject!(CoverReject::BufferUnavailable);
                    };
                    let mut rem_inputs = prog.used_inputs;
                    while rem_inputs != 0 {
                        let r = rem_inputs.trailing_zeros() as usize;
                        rem_inputs &= rem_inputs - 1;
                        let mut matching = st.vs.inputs.iter().filter(|vi| vi.register == r as u32);
                        let (Some(vi), None) = (matching.next(), matching.next()) else {
                            reject!(CoverReject::VsUnprovable);
                        };
                        let Some(elem) = layout.elements.iter().find(|e| {
                            e.index == vi.semantic_index
                                && e.semantic.eq_ignore_ascii_case(&vi.semantic)
                        }) else {
                            reject!(CoverReject::BufferUnavailable);
                        };
                        let slot = elem.slot as usize;
                        let slot_per_inst = (pipe.per_instance & (1u16 << slot)) != 0;
                        if slot_per_inst != (elem.step > 0)
                            || (slot_per_inst && pipe.rate[slot] > 1 && instances.0 > 0)
                        {
                            // Reject mixed per-vertex/per-instance slot aliasing and
                            // D3D11-vs-Metal step-rate divergence when start_instance > 0.
                            reject!(CoverReject::PipelineStageOrInstanced);
                        }
                        if elem.size == 0 || elem.size > 16 {
                            reject!(CoverReject::VsUnprovable);
                        }
                        let Some(vb) = self.bind.vbs.get(slot).and_then(Option::as_ref) else {
                            reject!(CoverReject::BufferUnavailable);
                        };
                        // Reject `external` producer-written rings (data race + TOCTOU; RP2 H5).
                        if vb.buffer.external
                            || vb.buffer.last_gpu_write_for_read() > self.completed
                        {
                            reject!(CoverReject::BufferUnavailable);
                        }
                        let vb_end = vb.end().min(vb.buffer.len);
                        for i in 0..n {
                            if (strip_cuts & (1u8 << i)) != 0 {
                                continue;
                            }
                            let idx = if slot_per_inst {
                                u64::from(instances.0)
                            } else {
                                vb_ids[i]
                            };
                            let byte_off = if vb.stride == 0 {
                                u64::from(vb.offset).checked_add(u64::from(elem.offset))
                            } else {
                                idx.checked_mul(u64::from(vb.stride))
                                    .and_then(|o| u64::from(vb.offset).checked_add(o))
                                    .and_then(|o| o.checked_add(u64::from(elem.offset)))
                            };
                            let Some(off) = byte_off else {
                                reject!(CoverReject::BufferUnavailable);
                            };
                            let Some(end) = off.checked_add(u64::from(elem.size)) else {
                                reject!(CoverReject::BufferUnavailable);
                            };
                            if end > vb_end {
                                reject!(CoverReject::BufferUnavailable);
                            }
                            let mut attr_buf = [0u8; 16];
                            let attr_len = elem.size as usize;
                            // SAFETY: `off..end <= vb_end <= vb.buffer.len`, `attr_len <= 16`,
                            // live non-external shared-storage MTLBuffer with no in-flight GPU
                            // writes (only this thread mutates non-external buffers).
                            unsafe {
                                std::ptr::copy_nonoverlapping(
                                    vb.buffer.buffer.contents().add(off as usize),
                                    attr_buf.as_mut_ptr(),
                                    attr_len,
                                );
                            }
                            let Some(words) =
                                decode_vertex_attr(elem.format, &attr_buf[..attr_len])
                            else {
                                reject!(CoverReject::VsUnprovable);
                            };
                            vert_inputs[i][r] = words;
                        }
                    }
                }

                // Single-read view of vertex-stage CB windows read by `prog.used_cbs`.
                let mut cb_slices: [&[u8]; MAX_CB_SLOTS] = [&[]; MAX_CB_SLOTS];
                let mut rem_cbs = prog.used_cbs;
                while rem_cbs != 0 {
                    let slot = rem_cbs.trailing_zeros() as usize;
                    rem_cbs &= rem_cbs - 1;
                    if slot >= MAX_CB_SLOTS {
                        reject!(CoverReject::VsUnprovable);
                    }
                    let max_rows = if prog.cb_max_row[slot] != u32::MAX {
                        prog.cb_max_row[slot].min(prog.cb_decl_size[slot])
                    } else {
                        prog.cb_decl_size[slot]
                    };
                    let max_bytes = u64::from(max_rows).saturating_mul(16);
                    match &self.bind.cbs[0][slot] {
                        Cb::None => reject!(CoverReject::BufferUnavailable),
                        Cb::Bytes => {
                            let bytes = &self.bind.cb_bytes[0][slot];
                            let cap = (bytes.len() as u64).min(max_bytes) as usize;
                            cb_slices[slot] = &bytes[..cap];
                        }
                        Cb::Buffer(b, off, size) => {
                            // Reject `external` producer-written rings and `CbSlab` slabs (no
                            // non-atomic slice across concurrently-written shared memory and no
                            // TOCTOU; RP2 H5).
                            if b.external
                                || b.is_cb_slab()
                                || b.last_gpu_write_for_read() > self.completed
                                || u64::from(*off) > b.len
                            {
                                reject!(CoverReject::BufferUnavailable);
                            }
                            let (_, data_len) = crate::bind::cb_bounds(b, *off, *size);
                            let cap = data_len.min(max_bytes) as usize;
                            if cap == 0 {
                                cb_slices[slot] = &[];
                            } else {
                                // SAFETY: `off + cap <= b.len`, `cap > 0`, live non-external
                                // shared-storage MTLBuffer with no in-flight GPU writes.
                                cb_slices[slot] = unsafe {
                                    std::slice::from_raw_parts(
                                        b.buffer.contents().add(*off as usize),
                                        cap,
                                    )
                                };
                            }
                        }
                    }
                }

                let read_cb = |slot: usize, row: usize| -> [u32; 4] {
                    let Some(bytes) = cb_slices.get(slot).copied() else {
                        return [0; 4];
                    };
                    let Some(base) = row.checked_mul(16) else {
                        return [0; 4];
                    };
                    let mut out = [0u32; 4];
                    for (lane, word) in out.iter_mut().enumerate() {
                        let at = base + lane * 4;
                        if at < bytes.len() {
                            // Zero-pad partial 1..3-byte tails to match `Bindings::prepare()`.
                            let mut tmp = [0u8; 4];
                            let take = (bytes.len() - at).min(4);
                            tmp[..take].copy_from_slice(&bytes[at..at + take]);
                            *word = u32::from_le_bytes(tmp);
                        }
                    }
                    out
                };

                for i in 0..n {
                    if (strip_cuts & (1u8 << i)) != 0 {
                        continue;
                    }
                    let Some((p, e)) =
                        prog.eval_vertex_with_err(&vert_inputs[i], sv_ids[i], 0, read_cb)
                    else {
                        reject!(CoverReject::VsUnprovable);
                    };
                    clip_verts[i] = p;
                    clip_errs[i] = e;
                    // Assign identical `origin` to vertices with identical VS inputs so shared
                    // quad diagonals retain bit-exact GPU evaluation even when `extra_eps > 0`.
                    for j in 0..i {
                        if (strip_cuts & (1u8 << j)) == 0
                            && (!prog.uses_vertex_id || sv_ids[i] == sv_ids[j])
                            && vert_inputs[i] == vert_inputs[j]
                        {
                            origins[i] = origins[j];
                            break;
                        }
                    }
                }
                false
            }
            _ => reject!(CoverReject::VsUnprovable),
        };

        // Stage 3: Watertight geometric proof against the render target.
        let params = CoverRectParams {
            strip,
            strip_cuts,
            viewport: vp,
            target: (pass_w, pass_h),
            samples,
            cull: st.raster.cull,
            winding: st.raster.winding,
            depth_clip: st.raster.clip,
            strict_z: has_depth && st.raster.bias != [0.0; 3],
        };
        if !triangles_cover_rect_with_err(&clip_verts[..n], &clip_errs[..n], &origins[..n], &params)
        {
            reject!(CoverReject::GeometryUncovered);
        }

        // Proved! Compute slot count and saved bytes.
        let slots = candidate_slots.count_ones();
        let mut bytes = 0u64;
        for (i, &b) in slot_bytes.iter().enumerate() {
            if (candidate_slots & (1u8 << i)) != 0 {
                bytes = bytes.saturating_add(b);
            }
        }

        if self.tbdr.cover_on() && !pass_opened && !enc_open {
            if let Some(pass) = self.pass.as_mut() {
                for i in 0..pass.count.min(COLOR_SLOTS) {
                    if (candidate_slots & (1u8 << i)) != 0 {
                        pass.loads[i] = Load::DontCare;
                    }
                }
                pass.cover_applied_mask = candidate_slots;
                // Committed to Tbdr only when `open_pass()` succeeds (`Ok(())`); dropped and
                // restored to `Load::Load` if Metal fails or P8 retries.
                pass.cover_pending = Some((slots, bytes, is_static));
            }
        } else if self.tbdr.cover_mode() == CoverMode::Log {
            self.tbdr.record_cover_proved(slots, bytes, is_static);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vmmate_gpucmd::cmd::{ColorAttachment, Data, DepthAttachment, ShaderStage, blend_ext};
    use vmmate_gpucmd::occlusion::{Dst as OccDst, Occlusion};
    use vmmate_gpucmd::wire::List;
    use vmmate_metal::{Blend, BlendFactor, BlendOp, write_mask};

    fn default_params(w: u32, h: u32) -> CoverRectParams {
        CoverRectParams {
            strip: false,
            strip_cuts: 0,
            viewport: (0.0, 0.0, w as f32, h as f32),
            target: (w, h),
            samples: 1,
            cull: CullMode::None,
            winding: Winding::Clockwise,
            depth_clip: DepthClip::Clip,
            strict_z: false,
        }
    }

    #[test]
    fn mode_parses_default_off_log_and_on() {
        assert_eq!(CoverMode::parse(None), CoverMode::Off);
        assert_eq!(CoverMode::parse(Some("")), CoverMode::Off);
        assert_eq!(CoverMode::parse(Some("0")), CoverMode::Off);
        assert_eq!(CoverMode::parse(Some("off")), CoverMode::Off);
        assert_eq!(CoverMode::parse(Some("false")), CoverMode::Off);
        assert_eq!(CoverMode::parse(Some("garbage")), CoverMode::Off);
        assert_eq!(CoverMode::parse(Some("log")), CoverMode::Log);
        assert_eq!(CoverMode::parse(Some(" DRY ")), CoverMode::Log);
        assert_eq!(CoverMode::parse(Some("1")), CoverMode::On);
        assert_eq!(CoverMode::parse(Some("on")), CoverMode::On);
        assert_eq!(CoverMode::parse(Some("TRUE")), CoverMode::On);
    }

    #[test]
    fn stats_record_and_format_line() {
        let mut s = CoverStats::default();
        assert!(s.format_line(CoverMode::On, 10).is_none());
        s.record_proved(2, 16 * 1024 * 1024, true);
        s.record_proved(1, 8 * 1024 * 1024, false);
        s.record_rejected(CoverReject::Blend);
        s.record_rejected(CoverReject::DepthStencil);
        assert_eq!(s.candidates, 4);
        assert_eq!(s.proved_passes, 2);
        assert_eq!(s.proved_loads, 3);
        assert_eq!(s.proved_static, 1);
        assert_eq!(s.proved_eval, 1);
        assert_eq!(s.rejected_total(), 2);
        assert!(s.format_line(CoverMode::Off, 2).is_none());
        assert!(s.format_line(CoverMode::On, 0).is_none());
        let line = s.format_line(CoverMode::On, 2).expect("stats line");
        assert!(line.contains("vmmate-gpu tbdr cover (On):"), "{line}");
        assert!(line.contains("12.00 MB/f saved"), "{line}");
        assert!(line.contains("blend 0.5"), "{line}");
        assert!(line.contains("depth 0.5"), "{line}");
        let log_line = s.format_line(CoverMode::Log, 2).expect("log line");
        assert!(log_line.contains("MB/f eligible"), "{log_line}");
    }

    #[test]
    fn format_channels_and_write_mask_rules() {
        assert_eq!(
            format_stored_channels(PixelFormat::R32Float),
            write_mask::RED
        );
        assert_eq!(
            format_stored_channels(PixelFormat::Rg32Float),
            write_mask::RED | write_mask::GREEN
        );
        assert_eq!(
            format_stored_channels(PixelFormat::Rg11b10Float),
            write_mask::RED | write_mask::GREEN | write_mask::BLUE
        );
        assert_eq!(
            format_stored_channels(PixelFormat::B5G6R5Unorm),
            write_mask::RED | write_mask::GREEN | write_mask::BLUE
        );
        assert_eq!(
            format_stored_channels(PixelFormat::Rgba16Float),
            write_mask::ALL
        );
        assert_eq!(
            format_stored_channels(PixelFormat::Bgra8Unorm),
            write_mask::ALL
        );
        assert_eq!(
            format_stored_channels(PixelFormat::BGR5A1Unorm),
            write_mask::ALL
        );
        assert_eq!(
            format_stored_channels(PixelFormat::Bgr10a2Unorm),
            write_mask::ALL
        );
        assert_eq!(format_stored_channels(PixelFormat::A8Unorm), 0xFF);
        assert_eq!(format_stored_channels(PixelFormat::Rgb9e5Float), 0xFF);
        assert_eq!(
            format_stored_channels(PixelFormat::Depth32FloatStencil8),
            0xFF
        );
        assert_eq!(format_stored_channels(PixelFormat::Bc7RgbaUnorm), 0xFF);

        // RG target with R|G mask passes; RGBA target with RGB mask fails
        let rg_mask = AttachmentBlend {
            blend: None,
            write_mask: write_mask::RED | write_mask::GREEN,
        };
        assert!(write_mask_covers_format(rg_mask, PixelFormat::Rg32Float));
        assert!(!write_mask_covers_format(rg_mask, PixelFormat::Rgba8Unorm));

        // Blending on -> rejected
        let blended = AttachmentBlend {
            blend: Some(Blend {
                src: BlendFactor::One,
                dst: BlendFactor::Zero,
                op: BlendOp::Add,
                src_alpha: BlendFactor::One,
                dst_alpha: BlendFactor::Zero,
                op_alpha: BlendOp::Add,
            }),
            write_mask: write_mask::ALL,
        };
        assert!(!write_mask_covers_format(blended, PixelFormat::Rgba8Unorm));

        // ALPHA_TO_RED sentinel bit -> rejected
        let a2r = AttachmentBlend {
            blend: None,
            write_mask: write_mask::ALL | blend_ext::ALPHA_TO_RED,
        };
        assert!(!write_mask_covers_format(a2r, PixelFormat::R8Unorm));
    }

    #[test]
    fn decode_vertex_attr_float_norm_and_raw_int_bits() {
        // Float2 -> (x, y, 0.0, 1.0)
        let mut f2 = Vec::new();
        f2.extend_from_slice(&(-1.0f32).to_le_bytes());
        f2.extend_from_slice(&0.5f32.to_le_bytes());
        assert_eq!(
            decode_vertex_attr(VertexFormat::FLOAT2, &f2),
            Some([
                (-1.0f32).to_bits(),
                0.5f32.to_bits(),
                0.0f32.to_bits(),
                1.0f32.to_bits(),
            ])
        );

        // Half2: -1.0 (0xBC00), 1.0 (0x3C00)
        let mut h2 = Vec::new();
        h2.extend_from_slice(&0xBC00u16.to_le_bytes());
        h2.extend_from_slice(&0x3C00u16.to_le_bytes());
        assert_eq!(
            decode_vertex_attr(VertexFormat::HALF2, &h2),
            Some([
                (-1.0f32).to_bits(),
                1.0f32.to_bits(),
                0.0f32.to_bits(),
                1.0f32.to_bits(),
            ])
        );

        // Half subnormal (0x0001 = 2^-24) and -0.0 (0x8000)
        let mut hsub = Vec::new();
        hsub.extend_from_slice(&0x0001u16.to_le_bytes());
        hsub.extend_from_slice(&0x8000u16.to_le_bytes());
        assert_eq!(
            decode_vertex_attr(VertexFormat::HALF2, &hsub),
            Some([
                (2.0f32.powi(-24)).to_bits(),
                (-0.0f32).to_bits(),
                0.0f32.to_bits(),
                1.0f32.to_bits(),
            ])
        );

        // Short2 (raw signed int) -> defaults are (0, 0, 0, 1u32), NOT 1.0f32!
        let mut s2 = Vec::new();
        s2.extend_from_slice(&(-3i16).to_le_bytes());
        s2.extend_from_slice(&7i16.to_le_bytes());
        assert_eq!(
            decode_vertex_attr(VertexFormat::SHORT2, &s2),
            Some([(-3i32) as u32, 7u32, 0, 1])
        );

        // UInt -> raw unsigned bits with (0, 0, 0, 1u32)
        assert_eq!(
            decode_vertex_attr(VertexFormat::UINT, &42u32.to_le_bytes()),
            Some([42, 0, 0, 1])
        );

        // Short2Normalized: -32768 -> -1.0, 32767 -> 1.0
        let mut sn2 = Vec::new();
        sn2.extend_from_slice(&i16::MIN.to_le_bytes());
        sn2.extend_from_slice(&i16::MAX.to_le_bytes());
        assert_eq!(
            decode_vertex_attr(VertexFormat(22), &sn2),
            Some([
                (-1.0f32).to_bits(),
                1.0f32.to_bits(),
                0.0f32.to_bits(),
                1.0f32.to_bits(),
            ])
        );

        // BGRA8Unorm swaps R and B
        assert_eq!(
            decode_vertex_attr(VertexFormat::UCHAR4_NORMALIZED_BGRA, &[0, 0, 255, 255]),
            Some([
                1.0f32.to_bits(),
                0.0f32.to_bits(),
                0.0f32.to_bits(),
                1.0f32.to_bits(),
            ])
        );

        // UInt1010102Normalized: all max -> (1, 1, 1, 1)
        assert_eq!(
            decode_vertex_attr(VertexFormat(41), &u32::MAX.to_le_bytes()),
            Some([1.0f32.to_bits(); 4])
        );

        // FloatRG11B10: exp=15, frac=0 on all 3 channels -> (1.0, 1.0, 1.0, 1.0)
        let rg11b10_ones: u32 = (15 << 6) | ((15 << 6) << 11) | ((15 << 5) << 22);
        assert_eq!(
            decode_vertex_attr(VertexFormat(54), &rg11b10_ones.to_le_bytes()),
            Some([1.0f32.to_bits(); 4])
        );

        // Truncated or unsupported -> None
        assert_eq!(decode_vertex_attr(VertexFormat::FLOAT3, &[0u8; 8]), None);
        assert_eq!(decode_vertex_attr(VertexFormat(999), &[0u8; 16]), None);
    }

    #[test]
    fn triangles_cover_rect_fullscreen_tri_cull_and_zclip() {
        // CW in Y-down screen space: (-1,1) [TL] -> (3,1) [far R] -> (-1,-3) [far B]
        let cw_tri = [
            [-1.0, 1.0, 0.0, 1.0],
            [3.0, 1.0, 0.0, 1.0],
            [-1.0, -3.0, 0.0, 1.0],
        ];
        let ccw_tri = [
            [-1.0, 1.0, 0.0, 1.0],
            [-1.0, -3.0, 0.0, 1.0],
            [3.0, 1.0, 0.0, 1.0],
        ];

        let mut p = default_params(1920, 1080);
        assert!(triangles_cover_rect(&cw_tri, &p));
        p.cull = CullMode::Back;
        p.winding = Winding::Clockwise;
        assert!(triangles_cover_rect(&cw_tri, &p));
        assert!(!triangles_cover_rect(&ccw_tri, &p)); // culled!
        p.winding = Winding::CounterClockwise;
        assert!(!triangles_cover_rect(&cw_tri, &p)); // culled!
        assert!(triangles_cover_rect(&ccw_tri, &p));

        // Z outside [0, w] rejected under Clip, accepted under Clamp
        let z_neg = [
            [-1.0, 1.0, -0.01, 1.0],
            [3.0, 1.0, 0.0, 1.0],
            [-1.0, -3.0, 0.0, 1.0],
        ];
        let mut p_clip = default_params(1920, 1080);
        assert!(!triangles_cover_rect(&z_neg, &p_clip));
        p_clip.depth_clip = DepthClip::Clamp;
        assert!(triangles_cover_rect(&z_neg, &p_clip));

        // strict_z (depth bias != 0) rejects z == 0.0 boundary
        let mut p_strict = default_params(1920, 1080);
        p_strict.strict_z = true;
        assert!(!triangles_cover_rect(&cw_tri, &p_strict));
        let z_mid = [
            [-1.0, 1.0, 0.5, 1.0],
            [3.0, 1.0, 0.5, 1.0],
            [-1.0, -3.0, 0.5, 1.0],
        ];
        assert!(triangles_cover_rect(&z_mid, &p_strict));

        // w <= 0, NaN/Inf, degenerate, inverted viewport, zero target -> rejected
        let w_neg = [
            [-1.0, 1.0, 0.0, -1.0],
            [3.0, 1.0, 0.0, 1.0],
            [-1.0, -3.0, 0.0, 1.0],
        ];
        assert!(!triangles_cover_rect(&w_neg, &default_params(64, 64)));
        let nan_tri = [
            [f32::NAN, 1.0, 0.0, 1.0],
            [3.0, 1.0, 0.0, 1.0],
            [-1.0, -3.0, 0.0, 1.0],
        ];
        assert!(!triangles_cover_rect(&nan_tri, &default_params(64, 64)));
        let degen = [
            [-1.0, 1.0, 0.0, 1.0],
            [3.0, 1.0, 0.0, 1.0],
            [1.0, 1.0, 0.0, 1.0],
        ];
        assert!(!triangles_cover_rect(&degen, &default_params(64, 64)));
        let mut p_neg_vp = default_params(64, 64);
        p_neg_vp.viewport = (0.0, 64.0, 64.0, -64.0);
        assert!(!triangles_cover_rect(&cw_tri, &p_neg_vp));
        assert!(!triangles_cover_rect(&cw_tri, &default_params(0, 64)));
    }

    #[test]
    fn triangles_cover_rect_quad_strip_list_cracks_and_sizes() {
        let strip_quad = [
            [-1.0, 1.0, 0.5, 1.0],  // TL
            [1.0, 1.0, 0.5, 1.0],   // TR
            [-1.0, -1.0, 0.5, 1.0], // BL
            [1.0, -1.0, 0.5, 1.0],  // BR
        ];
        let mut p = default_params(1920, 1080);
        p.strip = true;
        p.cull = CullMode::Back;
        p.winding = Winding::Clockwise;
        assert!(triangles_cover_rect(&strip_quad, &p));

        // MSAA 4x exact fullscreen quad passes; edge missing 0.0625 MSAA sample rejected
        let mut p_msaa = p;
        p_msaa.samples = 4;
        assert!(triangles_cover_rect(&strip_quad, &p_msaa));
        // On a 16x16 target, NDC x = -0.99 gives sx = 0.08 > 0.0625 (misses MSAA sample!)
        let mut p_msaa16 = default_params(16, 16);
        p_msaa16.strip = true;
        p_msaa16.samples = 4;
        let msaa_miss = [
            [-0.99, 1.0, 0.5, 1.0],
            [1.0, 1.0, 0.5, 1.0],
            [-0.99, -1.0, 0.5, 1.0],
            [1.0, -1.0, 0.5, 1.0],
        ];
        assert!(!triangles_cover_rect(&msaa_miss, &p_msaa16));

        // Primitive restart cut on vertex 2 -> rejected!
        let mut p_cut = p;
        p_cut.strip_cuts = 1 << 2;
        assert!(!triangles_cover_rect(&strip_quad, &p_cut));

        // 6-vertex triangle list with 1-ULP crack on shared diagonal -> MUST reject!
        let cracked_list = [
            [-1.0, 1.0, 0.5, 1.0],
            [1.0, 1.0, 0.5, 1.0],
            [-1.0, -1.0, 0.5, 1.0],
            [-1.0, -1.0, 0.5, 1.0],
            [f32::from_bits(1.0f32.to_bits() + 1), 1.0, 0.5, 1.0], // 1 ULP off!
            [1.0, -1.0, 0.5, 1.0],
        ];
        assert!(!triangles_cover_rect(
            &cracked_list,
            &default_params(1920, 1080)
        ));

        // Concave dart / non-convex quad (BR pulled inside TL-TR-BL triangle) -> rejected
        let concave_dart = [
            [-1.0, 1.0, 0.5, 1.0],  // TL
            [1.0, 1.0, 0.5, 1.0],   // TR
            [-1.0, -1.0, 0.5, 1.0], // BL
            [0.0, 0.0, 0.5, 1.0],   // reflex vertex at centre
        ];
        assert!(!triangles_cover_rect(&concave_dart, &p));

        // 1x1 target: full [0,1]x[0,1] covered, half [0,0.5]x[0,1] rejected
        let mut p1 = default_params(1, 1);
        p1.strip = true;
        assert!(triangles_cover_rect(&strip_quad, &p1));
        let half_quad = [
            [-1.0, 1.0, 0.5, 1.0],
            [0.0, 1.0, 0.5, 1.0],
            [-1.0, -1.0, 0.5, 1.0],
            [0.0, -1.0, 0.5, 1.0],
        ];
        assert!(!triangles_cover_rect(&half_quad, &p1));

        // Inset quad [-0.99, 0.99] on 1080p rejected (misses border pixels)
        let inset_quad = [
            [-0.99, 0.99, 0.5, 1.0],
            [0.99, 0.99, 0.5, 1.0],
            [-0.99, -0.99, 0.5, 1.0],
            [0.99, -0.99, 0.5, 1.0],
        ];
        assert!(!triangles_cover_rect(&inset_quad, &p));

        // Oversized viewport accepted; half viewport rejected
        let mut p_over = p;
        p_over.viewport = (-10.0, -10.0, 1940.0, 1100.0);
        assert!(triangles_cover_rect(&strip_quad, &p_over));
        let mut p_sub = p;
        p_sub.viewport = (0.0, 0.0, 960.0, 1080.0);
        assert!(!triangles_cover_rect(&strip_quad, &p_sub));
    }

    #[test]
    fn defer_whitelists_classify_state_vs_observing_cmds() {
        // State setters + buffer-only UpdateSubresource + Draw + EndPass may defer
        assert!(core_may_defer_pass(&Cmd::EndPass, |_| false));
        assert!(core_may_defer_pass(
            &Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            |_| false
        ));
        let upd = Cmd::UpdateSubresource {
            id: 7,
            subresource: 0,
            dst_box: None,
            row_pitch: 0,
            depth_pitch: 0,
            data: Data::None,
        };
        assert!(core_may_defer_pass(&upd, |id| id == 7));
        assert!(!core_may_defer_pass(&upd, |_| false));
        // Present, Fence, Clear*, BeginPass, Destroy, CreateTexture2D, CreateView MUST flush
        assert!(!core_may_defer_pass(&Cmd::Destroy { id: 1 }, |_| false));
        assert!(!core_may_defer_pass(
            &Cmd::CreateTexture2D {
                id: 1,
                desc: Default::default(),
                row_pitch: 0,
                init: Data::None,
            },
            |_| false
        ));
        assert!(!core_may_defer_pass(
            &Cmd::CreateView {
                id: 1,
                kind: vmmate_gpucmd::cmd::ViewKind::RenderTarget,
                desc: Default::default(),
            },
            |_| false
        ));
        assert!(!core_may_defer_pass(
            &Cmd::Present {
                texture: 1,
                hwnd: 0,
                sync_interval: 0,
                flags: 0,
            },
            |_| false
        ));
        assert!(!core_may_defer_pass(&Cmd::Fence { value: 1 }, |_| false));
        assert!(!core_may_defer_pass(
            &Cmd::ClearRenderTargetView {
                rtv: 1,
                color: [0.0; 4],
            },
            |_| false
        ));
        assert!(!core_may_defer_pass(
            &Cmd::BeginPass {
                colors: List::<ColorAttachment>::Slice(&[]),
                depth: DepthAttachment::default(),
            },
            |_| false
        ));

        // Ext whitelist vs flush
        assert!(ext_may_defer_pass(&Ext::DepthBounds { min: 0.0, max: 1.0 }));
        assert!(ext_may_defer_pass(&Ext::ResolveHint {
            src: 1,
            dst: 2,
            dst_subresource: 0,
        }));
        assert!(ext_may_defer_pass(&Ext::Occlusion(Occlusion::Begin {
            cell: 1,
            binary: false,
        })));
        assert!(!ext_may_defer_pass(&Ext::Occlusion(Occlusion::Copy {
            first: 0,
            count: 1,
            dst: OccDst::Buffer { id: 1, offset: 0 },
        })));
        assert!(!ext_may_defer_pass(&Ext::CopyResource { dst: 1, src: 2 }));
        assert!(!ext_may_defer_pass(&Ext::Discard { id: 1 }));
        assert!(!ext_may_defer_pass(&Ext::QueueLane { lane: 1 }));
        assert!(!ext_may_defer_pass(&Ext::ResolveSubresource {
            dst: 1,
            dst_subresource: 0,
            src: 2,
            src_subresource: 0,
            format: 28,
        }));
        assert!(!ext_may_defer_pass(&Ext::Dispatch { x: 1, y: 1, z: 1 }));
        assert!(!ext_may_defer_pass(&Ext::SetComputeShader { shader: 1 }));
        assert!(ext_may_defer_pass(&Ext::SetUnorderedAccessViews {
            stage: ShaderStage::Pixel,
            start_slot: 0,
            views: List::Slice(&[]),
            counts: List::Slice(&[]),
        }));
        assert!(!ext_may_defer_pass(&Ext::SetUnorderedAccessViews {
            stage: ShaderStage::Compute,
            start_slot: 0,
            views: List::Slice(&[]),
            counts: List::Slice(&[]),
        }));
        assert!(!ext_may_defer_pass(&Ext::CreateTexture1D {
            id: 1,
            desc: Default::default(),
            init: Data::None,
        }));
        assert!(!ext_may_defer_pass(&Ext::CreateTexture3D {
            id: 1,
            desc: Default::default(),
            row_pitch: 0,
            depth_pitch: 0,
            init: Data::None,
        }));
        assert!(!ext_may_defer_pass(&Ext::CreateUnorderedAccessView {
            id: 1,
            desc: Default::default(),
        }));
    }

    #[test]
    fn triangles_cover_rect_strip_cut_parity_and_huge_viewport_cancellation() {
        // Finding #2 regression: 4-vertex strip with a primitive-restart cut at index 0
        // resets strip parity to even at vertex 1, so (v1, v2, v3) has EVEN winding (not odd).
        // Make (v1, v2, v3) CCW (back-facing under Winding::Clockwise + CullMode::Back):
        let strip_after_cut = [
            [0.0, 0.0, 0.0, 1.0],   // idx 0: restart cut
            [-1.0, 1.0, 0.0, 1.0],  // idx 1: TL
            [-1.0, -3.0, 0.0, 1.0], // idx 2: far B -> (TL, far B, far R) is CCW!
            [3.0, 1.0, 0.0, 1.0],   // idx 3: far R
        ];
        let mut p_cut = default_params(64, 64);
        p_cut.strip = true;
        p_cut.strip_cuts = 1 << 0;
        p_cut.cull = CullMode::Back;
        p_cut.winding = Winding::Clockwise;
        assert!(
            !triangles_cover_rect(&strip_after_cut, &p_cut),
            "CCW triangle after strip restart cut must be back-face culled"
        );
        p_cut.winding = Winding::CounterClockwise;
        assert!(
            triangles_cover_rect(&strip_after_cut, &p_cut),
            "CCW triangle after strip restart cut must pass when front is CCW"
        );

        // Finding #3 regression: huge viewport (-500k, -500k, 1M, 1M) on 1x1 4x MSAA has
        // f32 cancellation error (~0.0625 px) when an edge sits at sx = 0.05 -> MUST reject!
        let mut p_huge = default_params(1, 1);
        p_huge.samples = 4;
        p_huge.viewport = (-500_000.0, -500_000.0, 1_000_000.0, 1_000_000.0);
        // Place left vertical edge at sx = 0.05 (ndc_x = (0.05 - (-500000))/1000000 * 2 - 1 = 1e-7)
        let left_ndc = ((0.05f64 + 500_000.0) / 1_000_000.0 * 2.0 - 1.0) as f32;
        let tri_near_edge = [
            [left_ndc, 0.5, 0.5, 1.0],
            [0.5, 0.5, 0.5, 1.0],
            [left_ndc, -0.5, 0.5, 1.0],
        ];
        assert!(
            !triangles_cover_rect(&tri_near_edge, &p_huge),
            "edge within f32 viewport cancellation error of MSAA sample must be rejected"
        );
    }

    /// Reference rasterizer with GPU-accurate `f32` projection, 1/256 fixed-point subpixel
    /// snapping, primitive-restart parity reset, and D3D11/Metal top-left fill rule.
    /// Returns true iff EVERY pixel centre `(x + 0.5, y + 0.5)` of `0..w x 0..h` (or every
    /// 4x MSAA sample offset when `samples == 4`) is covered by at least one surviving
    /// unclipped triangle.
    fn reference_rasterizer_covers(verts: &[[f32; 4]], params: &CoverRectParams) -> bool {
        let (vx, vy, vw, vh) = params.viewport;
        let (w, h) = params.target;
        let tris: Vec<([f32; 4], [f32; 4], [f32; 4])> = if params.strip {
            let mut out = Vec::new();
            let mut run_len = 0usize;
            for idx in 0..verts.len() {
                if (params.strip_cuts & (1u8 << idx)) != 0 {
                    run_len = 0;
                    continue;
                }
                run_len += 1;
                if run_len >= 3 {
                    let tri = if (run_len - 3).is_multiple_of(2) {
                        (verts[idx - 2], verts[idx - 1], verts[idx])
                    } else {
                        (verts[idx - 1], verts[idx - 2], verts[idx])
                    };
                    out.push(tri);
                }
            }
            out
        } else {
            (0..verts.len() / 3)
                .map(|k| (verts[3 * k], verts[3 * k + 1], verts[3 * k + 2]))
                .collect()
        };

        // Quantize vertex screen coords in `f32` -> 1/256 subpixel grid (matching Apple/D3D11 HW).
        let snap = |v: [f32; 4]| -> Option<(i64, i64)> {
            if !v.iter().all(|f| f.is_finite()) || v[3] <= 0.0 {
                return None;
            }
            if params.depth_clip == DepthClip::Clip && (v[2] < 0.0 || v[2] > v[3]) {
                return None;
            }
            let sx = vx + (v[0] / v[3] * 0.5 + 0.5) * vw;
            let sy = vy + (0.5 - v[1] / v[3] * 0.5) * vh;
            if !sx.is_finite() || !sy.is_finite() || sx.abs() > 1e7 || sy.abs() > 1e7 {
                return None;
            }
            Some((
                (f64::from(sx) * 256.0).round() as i64,
                (f64::from(sy) * 256.0).round() as i64,
            ))
        };

        // Surviving snapped triangles oriented CW (area2 > 0 in Y-down) for edge tests
        let mut live: Vec<[(i64, i64); 3]> = Vec::new();
        for (a, b, c) in tris {
            let (Some(pa), Some(pb), Some(pc)) = (snap(a), snap(b), snap(c)) else {
                continue;
            };
            let area2 = (pb.0 - pa.0) as i128 * (pc.1 - pa.1) as i128
                - (pb.1 - pa.1) as i128 * (pc.0 - pa.0) as i128;
            if area2 == 0 {
                continue;
            }
            let is_front = match params.winding {
                Winding::Clockwise => area2 > 0,
                Winding::CounterClockwise => area2 < 0,
            };
            let keep = match params.cull {
                CullMode::None => true,
                CullMode::Back => is_front,
                CullMode::Front => !is_front,
            };
            if !keep {
                continue;
            }
            if area2 > 0 {
                live.push([pa, pb, pc]);
            } else {
                live.push([pa, pc, pb]);
            }
        }
        if live.is_empty() {
            return false;
        }

        // Top-left rule in Y-down CW orientation:
        // Directed edge e = p0 -> p1. Interior is to the RIGHT of p0->p1 (cross > 0):
        //   cross(p1 - p0, q - p0) = (p1.x - p0.x)*(q.y - p0.y) - (p1.y - p0.y)*(q.x - p0.x)
        // Top edge: dy == 0 && dx > 0 (runs left-to-right on top of CW triangle)
        // Left edge: dy < 0 (runs bottom-to-top on left of CW triangle)
        let is_top_left = |p0: (i64, i64), p1: (i64, i64)| -> bool {
            let dx = p1.0 - p0.0;
            let dy = p1.1 - p0.1;
            dy < 0 || (dy == 0 && dx > 0)
        };
        let point_in_tri = |tri: [(i64, i64); 3], q: (i64, i64)| -> bool {
            for (i, j) in [(0, 1), (1, 2), (2, 0)] {
                let p0 = tri[i];
                let p1 = tri[j];
                let e = (p1.0 - p0.0) as i128 * (q.1 - p0.1) as i128
                    - (p1.1 - p0.1) as i128 * (q.0 - p0.0) as i128;
                if e < 0 || (e == 0 && !is_top_left(p0, p1)) {
                    return false;
                }
            }
            true
        };

        // Sample offsets in 1/256 pixel units: standard 1x centre (128, 128) or D3D11 4x MSAA
        let offsets: &[(i64, i64)] = if params.samples <= 1 {
            &[(128, 128)]
        } else {
            &[(96, 32), (224, 96), (32, 160), (160, 224)]
        };

        for y in 0..i64::from(h) {
            for x in 0..i64::from(w) {
                for &(ox, oy) in offsets {
                    let q = (x * 256 + ox, y * 256 + oy);
                    if !live.iter().any(|&t| point_in_tri(t, q)) {
                        return false;
                    }
                }
            }
        }
        true
    }

    #[test]
    fn property_proved_triangles_always_cover_reference_rasterizer() {
        // Deterministic PRNG (xorshift64*) testing 2,000 random 1-tri and 2-tri (strip &
        // list) geometries across varied target sizes, viewports, cull modes, windings, and
        // 1x/4x MSAA: EVERY 'true' verdict MUST cover 100% of samples in reference rasterizer.
        struct Rng(u64);
        impl Rng {
            fn u64(&mut self) -> u64 {
                self.0 ^= self.0 >> 12;
                self.0 ^= self.0 << 25;
                self.0 ^= self.0 >> 27;
                self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
            }
            fn f32(&mut self, lo: f32, hi: f32) -> f32 {
                let u = (self.u64() >> 40) as f32 / ((1u32 << 24) as f32);
                lo + (hi - lo) * u
            }
        }
        let mut rng = Rng(0x5EED_C0DE_1071_AA55);

        let sizes = [(1, 1), (3, 5), (8, 8), (17, 11), (32, 18)];
        let culls = [CullMode::None, CullMode::Back, CullMode::Front];
        let windings = [Winding::Clockwise, Winding::CounterClockwise];
        let mut proved_count = 0u32;

        for iter in 0..2500u32 {
            let (w, h) = sizes[(rng.u64() as usize) % sizes.len()];
            let kind = iter % 4;
            let strip = kind == 1 || kind == 3;
            let strip_cuts = if kind == 3 { 1u8 << 0 } else { 0 };
            let samples = if (iter % 5) == 0 { 4 } else { 1 };
            let cull = culls[(rng.u64() as usize) % culls.len()];
            let winding = windings[(rng.u64() as usize) % windings.len()];
            let vx = rng.f32(-4.0, 2.0);
            let vy = rng.f32(-4.0, 2.0);
            let vw = w as f32 + rng.f32(-2.0, 8.0);
            let vh = h as f32 + rng.f32(-2.0, 8.0);
            let params = CoverRectParams {
                strip,
                strip_cuts,
                viewport: (vx, vy, vw, vh),
                target: (w, h),
                samples,
                cull,
                winding,
                depth_clip: DepthClip::Clip,
                strict_z: false,
            };

            let verts: Vec<[f32; 4]> = match kind {
                // Random 3-vertex triangle (biased toward large triangles so many prove!)
                0 => (0..3)
                    .map(|k| {
                        let base = match k {
                            0 => (-1.5, 1.5),
                            1 => (3.2, 1.5),
                            _ => (-1.5, -3.2),
                        };
                        let wv = rng.f32(0.5, 2.5);
                        let z = rng.f32(-0.05, 1.05) * wv;
                        [
                            (base.0 + rng.f32(-1.2, 1.2)) * wv,
                            (base.1 + rng.f32(-1.2, 1.2)) * wv,
                            z,
                            wv,
                        ]
                    })
                    .collect(),
                // Random 4-vertex strip quad
                1 => {
                    let corners = [(-1.0, 1.0), (1.0, 1.0), (-1.0, -1.0), (1.0, -1.0)];
                    corners
                        .iter()
                        .map(|&(cx, cy)| {
                            let wv = rng.f32(0.5, 2.0);
                            let z = rng.f32(0.0, 1.0) * wv;
                            [
                                (cx + rng.f32(-0.4, 0.4)) * wv,
                                (cy + rng.f32(-0.4, 0.4)) * wv,
                                z,
                                wv,
                            ]
                        })
                        .collect()
                }
                // Random 5-vertex strip with restart cut at idx 0
                3 => {
                    let mut v = vec![[0.0, 0.0, 0.0, 1.0]];
                    let corners = [(-1.0, 1.0), (1.0, 1.0), (-1.0, -1.0), (1.0, -1.0)];
                    for &(cx, cy) in &corners {
                        let wv = rng.f32(0.5, 2.0);
                        v.push([
                            (cx + rng.f32(-0.4, 0.4)) * wv,
                            (cy + rng.f32(-0.4, 0.4)) * wv,
                            rng.f32(0.0, 1.0) * wv,
                            wv,
                        ]);
                    }
                    v
                }
                // Random 6-vertex quad sharing a bit-exact diagonal
                _ => {
                    let mut mk = |cx: f32, cy: f32| {
                        let wv = rng.f32(0.5, 2.0);
                        [
                            (cx + rng.f32(-0.4, 0.4)) * wv,
                            (cy + rng.f32(-0.4, 0.4)) * wv,
                            rng.f32(0.0, 1.0) * wv,
                            wv,
                        ]
                    };
                    let tl = mk(-1.0, 1.0);
                    let tr = mk(1.0, 1.0);
                    let bl = mk(-1.0, -1.0);
                    let br = mk(1.0, -1.0);
                    vec![tl, tr, bl, bl, tr, br]
                }
            };

            if triangles_cover_rect(&verts, &params) {
                proved_count += 1;
                assert!(
                    reference_rasterizer_covers(&verts, &params),
                    "SOUNDNESS FAILURE iter={iter}: prover claimed coverage but reference rasterizer missed a sample!\nparams={params:?}\nverts={verts:?}"
                );
            }
        }
        assert!(
            proved_count >= 100,
            "property test proved too few cases ({proved_count}) to be meaningful"
        );
    }

    #[test]
    fn lazy_open_decision_respects_default_off_and_guards() {
        // Default off (`cover_on == false`) NEVER defers open_pass().
        assert!(!cover_lazy_decision(false, true, false, 0b01));
        // TBDR off, dumping, or zero eligible slots NEVER defer.
        assert!(!cover_lazy_decision(true, false, false, 0b01));
        assert!(!cover_lazy_decision(true, true, true, 0b01));
        assert!(!cover_lazy_decision(true, true, false, 0));
        // Only active when cover_on && tbdr_on && !dumping && mask != 0.
        assert!(cover_lazy_decision(true, true, false, 0b01));
        assert!(cover_lazy_decision(true, true, false, 0b1010));
    }

    #[test]
    fn p8_retry_restores_cover_dontcare_back_to_load() {
        let mut loads = [Load::Load; COLOR_SLOTS];
        // Slot 0: Clear (must stay Clear on retry)
        // Slot 1: upgraded by G-COVER to DontCare (bit 1 in cover_mask -> MUST return to Load!)
        // Slot 2: originally DontCare (bit 2 NOT in cover_mask -> stays DontCare)
        // Slot 3: upgraded by G-COVER to DontCare (bit 3 in cover_mask -> trimmed past keep_len=3!)
        loads[0] = Load::Clear([0.2, 0.4, 0.6, 1.0]);
        loads[1] = Load::DontCare;
        loads[2] = Load::DontCare;
        loads[3] = Load::DontCare;
        let cover_mask = (1u8 << 1) | (1u8 << 3);
        let retried = restore_retry_loads(&loads, cover_mask, 3, 4);
        assert!(matches!(retried[0], Load::Clear(_)));
        assert!(
            matches!(retried[1], Load::Load),
            "G-COVER DontCare slot must be restored to Load::Load on P8 retry"
        );
        assert!(matches!(retried[2], Load::DontCare));
        assert!(matches!(retried[3], Load::DontCare));
        for slot in &retried[4..] {
            assert!(matches!(slot, Load::Load));
        }
    }

    #[test]
    fn select_cover_slots_handles_mrt_blend_mask_sample_mask_and_unwritten() {
        let clean = AttachmentBlend {
            blend: None,
            write_mask: write_mask::ALL,
        };
        let blended = AttachmentBlend {
            blend: Some(Blend {
                src: BlendFactor::One,
                dst: BlendFactor::One,
                op: BlendOp::Add,
                src_alpha: BlendFactor::One,
                dst_alpha: BlendFactor::One,
                op_alpha: BlendOp::Add,
            }),
            write_mask: write_mask::ALL,
        };
        let rgb_only = AttachmentBlend {
            blend: None,
            write_mask: write_mask::RED | write_mask::GREEN | write_mask::BLUE,
        };
        let mut targets = [clean; COLOR_SLOTS];
        let mut formats = [None; COLOR_SLOTS];
        formats[0] = Some(PixelFormat::Rgba16Float);
        formats[1] = Some(PixelFormat::Rgba8Unorm);
        formats[2] = Some(PixelFormat::Rg11b10Float);

        // MRT: slot 0 clean RGBA, slot 1 blended, slot 2 RGB-only on Rg11b10Float -> {0, 2} qualify!
        targets[1] = blended;
        targets[2] = rgb_only;
        assert_eq!(
            select_cover_slots(0b111, 0b111, false, u32::MAX, 0b1, &targets, &formats),
            Ok(0b101)
        );

        // Alpha-to-coverage or partial sample mask rejects all slots.
        assert_eq!(
            select_cover_slots(0b1, 0b1, true, u32::MAX, 0b1, &targets, &formats),
            Err(CoverReject::PsDiscardOrCov)
        );
        assert_eq!(
            select_cover_slots(0b1, 0b1, false, 0b0101, 0b1111, &targets, &formats),
            Err(CoverReject::PsDiscardOrCov)
        );

        // Dominant reject reasons: Blend > WriteMask > PsUnwritten.
        assert_eq!(
            select_cover_slots(0b010, 0b010, false, u32::MAX, 0b1, &targets, &formats),
            Err(CoverReject::Blend)
        );
        targets[0] = rgb_only; // RGB mask on RGBA16F -> misses Alpha
        assert_eq!(
            select_cover_slots(0b001, 0b001, false, u32::MAX, 0b1, &targets, &formats),
            Err(CoverReject::WriteMask)
        );
        targets[0] = clean;
        assert_eq!(
            select_cover_slots(0b001, 0b000, false, u32::MAX, 0b1, &targets, &formats),
            Err(CoverReject::PsUnwritten)
        );
    }

    #[test]
    fn lazy_open_lifecycle_state_machine_invariants() {
        // Model the exact BeginPass -> commands -> Draw / EndPass lifecycle using the real
        // `cover_lazy_decision`, `core_may_defer_pass`, and `ext_may_defer_pass` functions.
        #[derive(Debug, PartialEq, Eq)]
        enum OpenReason {
            EagerAtBeginPass,
            FlushedBeforeNonState,
            AtFirstDraw { upgraded_dontcare: bool },
            AtEndPassForClear,
            SkippedNoOp,
        }

        let simulate = |cover_on: bool,
                        loads_only: bool,
                        pre_draw_cmd: Option<Cmd<'_>>,
                        has_draw: bool,
                        draw_proved: bool|
         -> OpenReason {
            let lazy = cover_lazy_decision(cover_on, true, false, 0b01);
            if !lazy {
                return OpenReason::EagerAtBeginPass;
            }
            if let Some(cmd) = pre_draw_cmd
                && !loads_only
                && !core_may_defer_pass(&cmd, |id| id == 1)
            {
                return OpenReason::FlushedBeforeNonState;
            }
            if has_draw {
                return OpenReason::AtFirstDraw {
                    upgraded_dontcare: draw_proved,
                };
            }
            if !loads_only {
                OpenReason::AtEndPassForClear
            } else {
                OpenReason::SkippedNoOp
            }
        };

        // CoverMode::Off -> always eager (byte-identical to main).
        assert_eq!(
            simulate(false, true, None, true, true),
            OpenReason::EagerAtBeginPass
        );
        // Proved full-screen first draw -> opens at first draw with DontCare.
        assert_eq!(
            simulate(true, true, None, true, true),
            OpenReason::AtFirstDraw {
                upgraded_dontcare: true
            }
        );
        // Unproved first draw -> opens at first draw keeping Load::Load.
        assert_eq!(
            simulate(true, true, None, true, false),
            OpenReason::AtFirstDraw {
                upgraded_dontcare: false
            }
        );
        // Deferred pass with Clear + 0 draws -> flushes clear at EndPass!
        assert_eq!(
            simulate(true, false, None, false, false),
            OpenReason::AtEndPassForClear
        );
        // Deferred pass with Load-only + 0 draws -> skips no-op encoder cleanly!
        assert_eq!(
            simulate(true, true, None, false, false),
            OpenReason::SkippedNoOp
        );
        // Deferred pass with Clear interrupted by buffer UpdateSubresource -> stays deferred!
        let buf_upd = Cmd::UpdateSubresource {
            id: 1,
            subresource: 0,
            dst_box: None,
            row_pitch: 0,
            depth_pitch: 0,
            data: Data::None,
        };
        assert_eq!(
            simulate(true, false, Some(buf_upd), true, true),
            OpenReason::AtFirstDraw {
                upgraded_dontcare: true
            }
        );
        // Deferred pass with Clear interrupted by texture UpdateSubresource -> flushes clear!
        let tex_upd = Cmd::UpdateSubresource {
            id: 2,
            subresource: 0,
            dst_box: None,
            row_pitch: 0,
            depth_pitch: 0,
            data: Data::None,
        };
        assert_eq!(
            simulate(true, false, Some(tex_upd), true, true),
            OpenReason::FlushedBeforeNonState
        );
    }

    #[test]
    fn quad_guard_band_checks_opposite_vertices_o0_and_o1_rp2_h4() {
        // RP2 H4 exact failure scenario: 1000x1000 target, shared diagonal inside ±16384,
        // opposite vertex `o0` outside ±16384 (triggers asymmetric XY clipping on t0 only).
        let to_clip = |sx: f32, sy: f32| -> [f32; 4] {
            let ndc_x = (sx / 1000.0) * 2.0 - 1.0;
            let ndc_y = 1.0 - (sy / 1000.0) * 2.0;
            [ndc_x, ndc_y, 0.5, 1.0]
        };
        let d0 = to_clip(-2000.0, -2000.0);
        let d1 = to_clip(3000.0, 3000.0);
        let o1 = to_clip(2000.0, -1000.0);
        let o0_far = to_clip(-500_000.0, 500_000.0);
        let o0_near = to_clip(-1000.0, 2000.0);
        let p = default_params(1000, 1000);

        // o0 outside guard band -> rejected!
        assert!(!triangles_cover_rect(&[d0, d1, o0_far, d1, d0, o1], &p));
        // Symmetric o1 outside guard band -> rejected!
        let o1_far = to_clip(500_000.0, -500_000.0);
        assert!(!triangles_cover_rect(
            &[d0, d1, o0_near, d1, d0, o1_far],
            &p
        ));
        // All 4 vertices inside guard band -> accepted!
        assert!(triangles_cover_rect(&[d0, d1, o0_near, d1, d0, o1], &p));
    }

    #[test]
    fn fp_error_margin_rejects_z_clip_and_canceling_xy_880_m2_rp2_c1() {
        let p = default_params(100, 100);
        // Fullscreen CW quad at z == 0.0 (near plane)
        let verts = [
            [-1.0, 1.0, 0.0, 1.0],
            [1.0, 1.0, 0.0, 1.0],
            [1.0, -1.0, 0.0, 1.0],
            [-1.0, 1.0, 0.0, 1.0],
            [1.0, -1.0, 0.0, 1.0],
            [-1.0, -1.0, 0.0, 1.0],
        ];
        let origins = [0, 1, 2, 0, 2, 3];

        // Exact z == 0.0 (`err == 0`) passes.
        assert!(triangles_cover_rect_with_err(
            &verts,
            &[[0.0; 4]; 6],
            &origins,
            &p
        ));

        // Tainted z == 0.0 (`err[2] = 1.9e-9`, e.g., ortho `dp4` cancellation) MUST be rejected!
        let z_tainted = [[0.0, 0.0, 1.9e-9, 0.0]; 6];
        assert!(!triangles_cover_rect_with_err(
            &verts, &z_tainted, &origins, &p
        ));

        // Tainted z well inside (0, w) passes when shared diagonal has matching origins.
        let mut verts_mid_z = verts;
        for v in &mut verts_mid_z {
            v[2] = 0.5;
        }
        assert!(triangles_cover_rect_with_err(
            &verts_mid_z,
            &z_tainted,
            &origins,
            &p
        ));

        // Large canceling XY error (`err[0] = 0.05`, i.e., 2.5 px on 100 px target) rejects a
        // tight [-1, 1] quad (corners only 0.5 px inside!).
        let xy_cancel = [[0.05, 0.0, 0.0, 0.0]; 6];
        assert!(!triangles_cover_rect_with_err(
            &verts_mid_z,
            &xy_cancel,
            &origins,
            &p
        ));

        // Non-zero XY error on shared diagonal with MISMATCHED origins (distinct inputs that
        // collided on CPU) is rejected, whereas identical origins pass.
        let tiny_xy = [[1e-5, 1e-5, 0.0, 0.0]; 6];
        assert!(triangles_cover_rect_with_err(
            &verts_mid_z,
            &tiny_xy,
            &origins,
            &p
        ));
        let distinct_origins = [0, 1, 2, 3, 4, 5];
        assert!(!triangles_cover_rect_with_err(
            &verts_mid_z,
            &tiny_xy,
            &distinct_origins,
            &p
        ));
    }
}
