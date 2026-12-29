//! D3D11/DXGI enum values -> Metal (the subset vmmate-metal exposes).

use vmmate_dxbc::msl::ComponentType;
use vmmate_metal::{
    AddressMode, AttachmentBlend, Blend, BlendFactor, BlendOp, BorderColor, CompareFunction,
    CullMode, DepthClip, DepthStencilDesc, FillMode, Filter, IndexType, MipFilter, PixelFormat,
    Primitive, SamplerDesc, Stencil, StencilFace, StencilOp, VertexFormat, Winding, write_mask,
};

/// DXGI_FORMAT values used below.
pub mod dxgi {
    pub const UNKNOWN: u32 = 0;
    pub const R32G32B32A32_FLOAT: u32 = 2;
    pub const R32G32B32A32_UINT: u32 = 3;
    pub const R32G32B32A32_SINT: u32 = 4;
    pub const R32G32B32_FLOAT: u32 = 6;
    pub const R32G32B32_UINT: u32 = 7;
    pub const R32G32B32_SINT: u32 = 8;
    pub const R16G16B16A16_FLOAT: u32 = 10;
    pub const R16G16B16A16_UNORM: u32 = 11;
    pub const R16G16B16A16_SINT: u32 = 14;
    pub const R32G32_FLOAT: u32 = 16;
    pub const R32G32_UINT: u32 = 17;
    pub const R32G32_SINT: u32 = 18;
    pub const R8G8B8A8_TYPELESS: u32 = 27;
    pub const R8G8B8A8_UNORM: u32 = 28;
    pub const R8G8B8A8_UNORM_SRGB: u32 = 29;
    pub const R8G8B8A8_UINT: u32 = 30;
    pub const R16G16_FLOAT: u32 = 34;
    pub const R16G16_SINT: u32 = 38;
    pub const R32_FLOAT: u32 = 41;
    pub const R32_UINT: u32 = 42;
    pub const R32_SINT: u32 = 43;
    pub const R16_UINT: u32 = 57;
    pub const B8G8R8A8_UNORM: u32 = 87;
    pub const B8G8R8A8_TYPELESS: u32 = 90;
    pub const B8G8R8A8_UNORM_SRGB: u32 = 91;
    pub const R16G16B16A16_TYPELESS: u32 = 9;
    pub const R32G32B32A32_TYPELESS: u32 = 1;
    pub const R32G8X24_TYPELESS: u32 = 19;
    pub const D32_FLOAT_S8X24_UINT: u32 = 20;
    pub const R32_TYPELESS: u32 = 39;
    pub const D32_FLOAT: u32 = 40;
    pub const R24G8_TYPELESS: u32 = 44;
    pub const D24_UNORM_S8_UINT: u32 = 45;
    pub const X24_TYPELESS_G8_UINT: u32 = 47;
    pub const X32_TYPELESS_G8X24_UINT: u32 = 22;
    pub const R16_TYPELESS: u32 = 53;
    pub const D16_UNORM: u32 = 55;
    pub const R16G16B16A16_UINT: u32 = 12;
    pub const R32G32_TYPELESS: u32 = 15;
    pub const R10G10B10A2_TYPELESS: u32 = 23;
    pub const R10G10B10A2_UNORM: u32 = 24;
    pub const R11G11B10_FLOAT: u32 = 26;
    pub const R16G16_TYPELESS: u32 = 33;
    pub const R16G16_UNORM: u32 = 35;
    pub const R8G8_TYPELESS: u32 = 48;
    pub const R8G8_UNORM: u32 = 49;
    pub const R16_FLOAT: u32 = 54;
    pub const R16_UNORM: u32 = 56;
    pub const R8_TYPELESS: u32 = 60;
    pub const R8_UNORM: u32 = 61;
    pub const R8_UINT: u32 = 62;
    pub const R8G8_UINT: u32 = 50;
    pub const R16G16_UINT: u32 = 36;
    pub const R8G8B8A8_SNORM: u32 = 31;
    pub const R8G8B8A8_SINT: u32 = 32;
    pub const B8G8R8X8_UNORM: u32 = 88;
    pub const B8G8R8X8_TYPELESS: u32 = 92;
    pub const B8G8R8X8_UNORM_SRGB: u32 = 93;
    pub const R16G16B16A16_SNORM: u32 = 13;
    pub const R32G32_SINT_: u32 = 18;
    pub const R10G10B10A2_UINT: u32 = 25;
    pub const R16G16_SNORM: u32 = 37;
    pub const R8G8_SNORM: u32 = 51;
    pub const R8G8_SINT: u32 = 52;
    pub const R16_SNORM: u32 = 58;
    pub const R16_SINT: u32 = 59;
    pub const R8_SNORM: u32 = 63;
    pub const R8_SINT: u32 = 64;
    pub const A8_UNORM: u32 = 65;
    pub const B5G6R5_UNORM: u32 = 85;
    pub const B5G5R5A1_UNORM: u32 = 86;
    pub const B4G4R4A4_UNORM: u32 = 115;
    pub const R9G9B9E5_SHAREDEXP: u32 = 67;
    pub const BC1_TYPELESS: u32 = 70;
    pub const BC1_UNORM: u32 = 71;
    pub const BC1_UNORM_SRGB: u32 = 72;
    pub const BC2_TYPELESS: u32 = 73;
    pub const BC2_UNORM: u32 = 74;
    pub const BC2_UNORM_SRGB: u32 = 75;
    pub const BC3_TYPELESS: u32 = 76;
    pub const BC3_UNORM: u32 = 77;
    pub const BC3_UNORM_SRGB: u32 = 78;
    pub const BC4_TYPELESS: u32 = 79;
    pub const BC4_UNORM: u32 = 80;
    pub const BC4_SNORM: u32 = 81;
    pub const BC5_TYPELESS: u32 = 82;
    pub const BC5_UNORM: u32 = 83;
    pub const BC5_SNORM: u32 = 84;
    pub const BC6H_TYPELESS: u32 = 94;
    pub const BC6H_UF16: u32 = 95;
    pub const BC6H_SF16: u32 = 96;
    pub const BC7_TYPELESS: u32 = 97;
    pub const BC7_UNORM: u32 = 98;
    pub const BC7_UNORM_SRGB: u32 = 99;
}

/// D3D11_BIND_DEPTH_STENCIL.
pub const BIND_DEPTH_STENCIL: u32 = 0x40;

/// Format of a new texture: typeless depth formats become depth formats when the
/// texture binds as a depth/stencil target.
pub fn texture_format(f: u32, bind_flags: u32) -> Option<PixelFormat> {
    use dxgi::*;
    if bind_flags & BIND_DEPTH_STENCIL != 0 {
        match f {
            R32_TYPELESS => return Some(PixelFormat::Depth32Float),
            R16_TYPELESS => return Some(PixelFormat::Depth16Unorm),
            _ => {}
        }
    }
    // The depth + stencil families have no colour meaning: a texture of them is depth +
    // stencil storage whatever its bind flags (the staging textures apps copy depth into
    // and Map), so copies between them are same-format blits.
    match f {
        R24G8_TYPELESS | R32G8X24_TYPELESS => Some(PixelFormat::Depth32FloatStencil8),
        _ => pixel_format(f),
    }
}

/// Texture / render-target / view format. Apple GPUs have no 24-bit depth: D24S8 is
/// stored as D32F + S8 (more precise; same results for depth tests).
pub fn pixel_format(f: u32) -> Option<PixelFormat> {
    use dxgi::*;
    Some(match f {
        D32_FLOAT => PixelFormat::Depth32Float,
        D24_UNORM_S8_UINT | D32_FLOAT_S8X24_UINT => PixelFormat::Depth32FloatStencil8,
        D16_UNORM => PixelFormat::Depth16Unorm,
        R8G8B8A8_UNORM | R8G8B8A8_TYPELESS => PixelFormat::Rgba8Unorm,
        R8G8B8A8_UNORM_SRGB => PixelFormat::Rgba8UnormSrgb,
        B8G8R8A8_UNORM | B8G8R8A8_TYPELESS => PixelFormat::Bgra8Unorm,
        B8G8R8A8_UNORM_SRGB => PixelFormat::Bgra8UnormSrgb,
        R16G16B16A16_FLOAT | R16G16B16A16_TYPELESS => PixelFormat::Rgba16Float,
        R32G32B32A32_FLOAT | R32G32B32A32_TYPELESS => PixelFormat::Rgba32Float,
        R32G32B32A32_UINT => PixelFormat::Rgba32Uint,
        R32G32B32A32_SINT => PixelFormat::Rgba32Sint,
        R16G16B16A16_UNORM => PixelFormat::Rgba16Unorm,
        R16G16B16A16_UINT => PixelFormat::Rgba16Uint,
        R32G32_FLOAT | R32G32_TYPELESS => PixelFormat::Rg32Float,
        R10G10B10A2_UNORM | R10G10B10A2_TYPELESS => PixelFormat::Rgb10a2Unorm,
        R11G11B10_FLOAT => PixelFormat::Rg11b10Float,
        R8G8B8A8_UINT => PixelFormat::Rgba8Uint,
        R16G16_FLOAT | R16G16_TYPELESS => PixelFormat::Rg16Float,
        R16G16_UNORM => PixelFormat::Rg16Unorm,
        R32_FLOAT | R32_TYPELESS => PixelFormat::R32Float,
        R32_UINT => PixelFormat::R32Uint,
        R32_SINT => PixelFormat::R32Sint,
        R8G8_UNORM | R8G8_TYPELESS => PixelFormat::Rg8Unorm,
        R16_FLOAT => PixelFormat::R16Float,
        R16_UNORM | R16_TYPELESS => PixelFormat::R16Unorm,
        R16_UINT => PixelFormat::R16Uint,
        R8_UNORM | R8_TYPELESS => PixelFormat::R8Unorm,
        R8_UINT => PixelFormat::R8Uint,
        R8G8_UINT => PixelFormat::Rg8Uint,
        R16G16_UINT => PixelFormat::Rg16Uint,
        R32G32_UINT => PixelFormat::Rg32Uint,
        R8G8B8A8_SNORM => PixelFormat::Rgba8Snorm,
        R8G8B8A8_SINT => PixelFormat::Rgba8Sint,
        // X8 formats: stored as BGRA8 (SRVs swizzle alpha to 1, see `is_x8`)
        B8G8R8X8_UNORM | B8G8R8X8_TYPELESS => PixelFormat::Bgra8Unorm,
        B8G8R8X8_UNORM_SRGB => PixelFormat::Bgra8UnormSrgb,
        R16G16B16A16_SNORM => PixelFormat::Rgba16Snorm,
        R16G16B16A16_SINT => PixelFormat::Rgba16Sint,
        R32G32_SINT_ => PixelFormat::Rg32Sint,
        R10G10B10A2_UINT => PixelFormat::Rgb10a2Uint,
        R16G16_SNORM => PixelFormat::Rg16Snorm,
        R16G16_SINT => PixelFormat::Rg16Sint,
        R8G8_SNORM => PixelFormat::Rg8Snorm,
        R8G8_SINT => PixelFormat::Rg8Sint,
        R16_SNORM => PixelFormat::R16Snorm,
        R16_SINT => PixelFormat::R16Sint,
        R8_SNORM => PixelFormat::R8Snorm,
        R8_SINT => PixelFormat::R8Sint,
        A8_UNORM => PixelFormat::A8Unorm,
        // packed 16-bit (protocol 1.37): the same bits as D3D's, except that ABGR4 holds the
        // channels rotated one nibble (SRVs read through `format_swizzle`)
        B5G6R5_UNORM => PixelFormat::B5G6R5Unorm,
        B5G5R5A1_UNORM => PixelFormat::BGR5A1Unorm,
        B4G4R4A4_UNORM => PixelFormat::ABGR4Unorm,
        R9G9B9E5_SHAREDEXP => PixelFormat::Rgb9e5Float,
        BC1_TYPELESS | BC1_UNORM => PixelFormat::Bc1Rgba,
        BC1_UNORM_SRGB => PixelFormat::Bc1RgbaSrgb,
        BC2_TYPELESS | BC2_UNORM => PixelFormat::Bc2Rgba,
        BC2_UNORM_SRGB => PixelFormat::Bc2RgbaSrgb,
        BC3_TYPELESS | BC3_UNORM => PixelFormat::Bc3Rgba,
        BC3_UNORM_SRGB => PixelFormat::Bc3RgbaSrgb,
        BC4_TYPELESS | BC4_UNORM => PixelFormat::Bc4RUnorm,
        BC4_SNORM => PixelFormat::Bc4RSnorm,
        BC5_TYPELESS | BC5_UNORM => PixelFormat::Bc5RgUnorm,
        BC5_SNORM => PixelFormat::Bc5RgSnorm,
        BC6H_TYPELESS | BC6H_UF16 => PixelFormat::Bc6hRgbUfloat,
        BC6H_SF16 => PixelFormat::Bc6hRgbFloat,
        BC7_TYPELESS | BC7_UNORM => PixelFormat::Bc7RgbaUnorm,
        BC7_UNORM_SRGB => PixelFormat::Bc7RgbaUnormSrgb,
        _ => return None,
    })
}

/// B8G8R8X8 formats: stored as BGRA8; shader resource views read alpha as 1 (a swizzled
/// view), as D3D defines X channels.
pub fn is_x8(f: u32) -> bool {
    use dxgi::*;
    matches!(f, B8G8R8X8_UNORM | B8G8R8X8_TYPELESS | B8G8R8X8_UNORM_SRGB)
}

/// B4G4R4A4: stored as Metal's ABGR4, whose top nibble (D3D's alpha) reads as red. Shader
/// resource views put the channels back with a swizzle; it is sampled only (no render
/// target or UAV view writes it in D3D's order).
pub fn is_rotated_4444(f: u32) -> bool {
    f == dxgi::B4G4R4A4_UNORM
}

/// The stencil SRV formats of the depth + stencil families: they read stencil in green
/// (a `X32Stencil8` view, swizzled).
pub fn is_stencil_view_format(f: u32) -> bool {
    matches!(
        f,
        dxgi::X24_TYPELESS_G8_UINT | dxgi::X32_TYPELESS_G8X24_UINT
    )
}

/// Formats a depth texture may be viewed with (all read its depth as is; Metal never
/// reinterprets depth): its own DSV formats and the R*_FLOAT/UNORM SRV formats.
pub fn is_depth_view_format(f: u32) -> bool {
    use dxgi::*;
    matches!(
        f,
        UNKNOWN
            | R32G8X24_TYPELESS
            | D32_FLOAT_S8X24_UINT
            | 21 // R32_FLOAT_X8X24_TYPELESS
            | R32_TYPELESS
            | D32_FLOAT
            | R32_FLOAT
            | R24G8_TYPELESS
            | D24_UNORM_S8_UINT
            | 46 // R24_UNORM_X8_TYPELESS
            | R16_TYPELESS
            | D16_UNORM
            | R16_UNORM
    )
}

/// Input-layout element format -> (Metal vertex format, size in bytes).
pub fn vertex_format(f: u32) -> Option<(VertexFormat, u32)> {
    use dxgi::*;
    Some(match f {
        R32G32B32A32_FLOAT => (VertexFormat::FLOAT4, 16),
        R32G32B32_FLOAT => (VertexFormat::FLOAT3, 12),
        R32G32_FLOAT => (VertexFormat::FLOAT2, 8),
        R32_FLOAT => (VertexFormat::FLOAT, 4),
        R32G32B32A32_UINT => (VertexFormat::UINT4, 16),
        R32G32B32_UINT => (VertexFormat(38), 12), // MTLVertexFormatUInt3
        R32G32_UINT => (VertexFormat(37), 8),     // MTLVertexFormatUInt2
        R32_UINT => (VertexFormat::UINT, 4),
        R32G32B32A32_SINT => (VertexFormat::INT4, 16),
        R32G32B32_SINT => (VertexFormat(34), 12), // MTLVertexFormatInt3
        R32G32_SINT => (VertexFormat(33), 8),     // MTLVertexFormatInt2
        R32_SINT => (VertexFormat(32), 4),        // MTLVertexFormatInt
        R16G16B16A16_FLOAT => (VertexFormat::HALF4, 8),
        R16G16_FLOAT => (VertexFormat::HALF2, 4),
        R16G16B16A16_UNORM => (VertexFormat(21), 8), // MTLVertexFormatUShort4Normalized
        R16G16B16A16_SINT => (VertexFormat(18), 8),  // MTLVertexFormatShort4
        R16G16_SINT => (VertexFormat::SHORT2, 4),
        R8G8B8A8_UNORM => (VertexFormat::UCHAR4_NORMALIZED, 4),
        R8G8B8A8_UINT => (VertexFormat(3), 4), // MTLVertexFormatUChar4
        B8G8R8A8_UNORM => (VertexFormat::UCHAR4_NORMALIZED_BGRA, 4),
        // The rest of D3D11's input-assembler formats (MTLVertexFormat values).
        R16G16B16A16_UINT => (VertexFormat(15), 8), // UShort4
        R16G16B16A16_SNORM => (VertexFormat(24), 8), // Short4Normalized
        R10G10B10A2_UNORM => (VertexFormat(41), 4), // UInt1010102Normalized
        R11G11B10_FLOAT => (VertexFormat(54), 4),   // FloatRG11B10
        R8G8B8A8_SNORM => (VertexFormat(12), 4),    // Char4Normalized
        R8G8B8A8_SINT => (VertexFormat(6), 4),      // Char4
        R16G16_UNORM => (VertexFormat(19), 4),      // UShort2Normalized
        R16G16_UINT => (VertexFormat(13), 4),       // UShort2
        R16G16_SNORM => (VertexFormat(22), 4),      // Short2Normalized
        R8G8_UNORM => (VertexFormat(7), 2),         // UChar2Normalized
        R8G8_UINT => (VertexFormat(1), 2),          // UChar2
        R8G8_SNORM => (VertexFormat(10), 2),        // Char2Normalized
        R8G8_SINT => (VertexFormat(4), 2),          // Char2
        R16_FLOAT => (VertexFormat(53), 2),         // Half
        R16_UNORM => (VertexFormat(51), 2),         // UShortNormalized
        R16_UINT => (VertexFormat(49), 2),          // UShort
        R16_SNORM => (VertexFormat(52), 2),         // ShortNormalized
        R16_SINT => (VertexFormat(50), 2),          // Short
        R8_UNORM => (VertexFormat(47), 1),          // UCharNormalized
        R8_UINT => (VertexFormat(45), 1),           // UChar
        R8_SNORM => (VertexFormat(48), 1),          // CharNormalized
        R8_SINT => (VertexFormat(46), 1),           // Char
        _ => return None,
    })
}

/// The data class of an input-layout format (vertex_format's subset): must match the
/// shader input's component type.
pub fn vertex_class(f: u32) -> ComponentType {
    use dxgi::*;
    match f {
        R32G32B32A32_UINT | R32G32B32_UINT | R32G32_UINT | R32_UINT | R8G8B8A8_UINT
        | R16G16B16A16_UINT | R16G16_UINT | R8G8_UINT | R16_UINT | R8_UINT => ComponentType::Uint,
        R32G32B32A32_SINT | R32G32B32_SINT | R32G32_SINT | R32_SINT | R16G16B16A16_SINT
        | R16G16_SINT | R8G8B8A8_SINT | R8G8_SINT | R16_SINT | R8_SINT => ComponentType::Sint,
        _ => ComponentType::Float,
    }
}

/// D3D11_PRIMITIVE_TOPOLOGY -> Metal primitive (lists and strips; no adjacency/patches).
pub fn primitive(t: u32) -> Option<Primitive> {
    Some(match t {
        1 => Primitive::Point,
        2 => Primitive::Line,
        3 => Primitive::LineStrip,
        4 => Primitive::Triangle,
        5 => Primitive::TriangleStrip,
        // patch lists: only tessellated draws take them (their output is triangles)
        33..=64 => Primitive::Triangle,
        _ => return None,
    })
}

/// D3D11_COMPARISON_FUNC (1..=8) -> Metal.
pub fn compare(f: u32) -> Option<CompareFunction> {
    use CompareFunction::*;
    Some(match f {
        1 => Never,
        2 => Less,
        3 => Equal,
        4 => LessEqual,
        5 => Greater,
        6 => NotEqual,
        7 => GreaterEqual,
        8 => Always,
        _ => return None,
    })
}

/// D3D11_BLEND (1..=19; 12/13 are the protocol's constant-alpha factors,
/// `vmmate_gpucmd::cmd::blend_ext`) -> Metal.
fn blend_factor(b: u8) -> Option<BlendFactor> {
    use BlendFactor::*;
    Some(match b {
        1 => Zero,
        2 => One,
        3 => SourceColor,
        4 => OneMinusSourceColor,
        5 => SourceAlpha,
        6 => OneMinusSourceAlpha,
        7 => DestinationAlpha,
        8 => OneMinusDestinationAlpha,
        9 => DestinationColor,
        10 => OneMinusDestinationColor,
        11 => SourceAlphaSaturated,
        12 => BlendAlpha,
        13 => OneMinusBlendAlpha,
        // BLEND_FACTOR: Metal's BlendColor reads the constant's alpha in the alpha channel
        14 => BlendColor,
        15 => OneMinusBlendColor,
        16 => Source1Color,
        17 => OneMinusSource1Color,
        18 => Source1Alpha,
        19 => OneMinusSource1Alpha,
        _ => return None,
    })
}

/// D3D11_BLEND_OP (1..=5) -> Metal.
fn blend_op(op: u8) -> Option<BlendOp> {
    Some(match op {
        1 => BlendOp::Add,
        2 => BlendOp::Subtract,
        3 => BlendOp::ReverseSubtract,
        4 => BlendOp::Min,
        5 => BlendOp::Max,
        _ => return None,
    })
}

/// D3D11_RENDER_TARGET_BLEND_DESC -> Metal (factors are only checked when enabled).
pub fn blend(b: &vmmate_gpucmd::cmd::RtBlend) -> Result<AttachmentBlend, &'static str> {
    // D3D11_COLOR_WRITE_ENABLE R 1, G 2, B 4, A 8; Metal R 8, G 4, B 2, A 1.
    let m = b.write_mask;
    let write_mask = [
        (1, write_mask::RED),
        (2, write_mask::GREEN),
        (4, write_mask::BLUE),
        (8, write_mask::ALPHA),
    ]
    .iter()
    .filter(|(d, _)| m & d != 0)
    .fold(0, |acc, (_, mtl)| acc | mtl)
        | (m & vmmate_gpucmd::cmd::blend_ext::ALPHA_TO_RED);
    let blend = if b.enable {
        let f = |v| blend_factor(v).ok_or("blend factor");
        let o = |v| blend_op(v).ok_or("blend operation");
        Some(Blend {
            src: f(b.src)?,
            dst: f(b.dst)?,
            op: o(b.op)?,
            src_alpha: f(b.src_alpha)?,
            dst_alpha: f(b.dst_alpha)?,
            op_alpha: o(b.op_alpha)?,
        })
    } else {
        None
    };
    Ok(AttachmentBlend { blend, write_mask })
}

/// A resolved D3D11 rasterizer state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Raster {
    pub cull: CullMode,
    pub winding: Winding,
    pub fill: FillMode,
    pub clip: DepthClip,
    /// DepthBias, SlopeScaledDepthBias, DepthBiasClamp.
    pub bias: [f32; 3],
    pub scissor: bool,
}

impl Default for Raster {
    /// D3D11's default rasterizer state: solid, cull back, clockwise front, depth clip.
    fn default() -> Self {
        Raster {
            cull: CullMode::Back,
            winding: Winding::Clockwise,
            fill: FillMode::Fill,
            clip: DepthClip::Clip,
            bias: [0.0; 3],
            scissor: false,
        }
    }
}

/// D3D11_RASTERIZER_DESC -> Metal encoder state.
///
pub fn rasterizer(d: &vmmate_gpucmd::cmd::RasterizerDesc) -> Result<Raster, &'static str> {
    let fill = match d.fill {
        2 => FillMode::Lines, // D3D11_FILL_WIREFRAME
        3 => FillMode::Fill,  // D3D11_FILL_SOLID
        _ => return Err("fill mode"),
    };
    let cull = match d.cull {
        1 => CullMode::None,
        2 => CullMode::Front,
        3 => CullMode::Back,
        _ => return Err("cull mode"),
    };
    let bias = [
        d.depth_bias as f32,
        d.slope_scaled_depth_bias,
        d.depth_bias_clamp,
    ];
    if bias.iter().any(|v| !v.is_finite()) {
        return Err("depth bias");
    }
    Ok(Raster {
        cull,
        // D3D's FrontCounterClockwise and Metal's winding both name the orientation a
        // viewer sees (NDC y up and screen y down show the same picture): D3D's default
        // front face is clockwise (the classic top -> bottom-right -> bottom-left
        // triangle draws with CullBack), Metal's Clockwise keeps it. Same as wined3d
        // (GL_CW / VK_FRONT_FACE_CLOCKWISE for FrontCounterClockwise = FALSE).
        winding: if d.front_ccw {
            Winding::CounterClockwise
        } else {
            Winding::Clockwise
        },
        fill,
        clip: if d.depth_clip {
            DepthClip::Clip
        } else {
            DepthClip::Clamp
        },
        bias,
        scissor: d.scissor,
    })
}

/// D3D11_STENCIL_OP (1..=8) -> Metal (same order, shifted by one).
fn stencil_op(op: u8) -> Option<StencilOp> {
    use StencilOp::*;
    Some(match op {
        1 => Keep,
        2 => Zero,
        3 => Replace,
        4 => IncrementClamp,
        5 => DecrementClamp,
        6 => Invert,
        7 => IncrementWrap,
        8 => DecrementWrap,
        _ => return None,
    })
}

/// D3D11_DEPTH_STENCIL_DESC -> Metal. Disabled parts are not validated (D3D ignores
/// them too).
pub fn depth_stencil(
    d: &vmmate_gpucmd::cmd::DepthStencilDesc,
) -> Result<DepthStencilDesc, &'static str> {
    let mut out = DepthStencilDesc::DISABLED;
    if d.depth_enable {
        out.depth_compare = compare(d.depth_func.into()).ok_or("depth function")?;
        out.depth_write = d.depth_write;
    }
    if d.stencil_enable {
        let face = |f: &vmmate_gpucmd::cmd::StencilFace| {
            Some(StencilFace {
                compare: compare(f.func.into())?,
                fail: stencil_op(f.fail)?,
                depth_fail: stencil_op(f.depth_fail)?,
                pass: stencil_op(f.pass)?,
            })
        };
        out.stencil = Some(Stencil {
            front: face(&d.front).ok_or("stencil face")?,
            back: face(&d.back).ok_or("stencil face")?,
            read_mask: d.stencil_read_mask,
            write_mask: d.stencil_write_mask,
        });
    }
    Ok(out)
}

/// D3D11's default depth/stencil state: depth test LESS with writes, no stencil.
pub fn default_depth_stencil() -> vmmate_gpucmd::cmd::DepthStencilDesc {
    vmmate_gpucmd::cmd::DepthStencilDesc {
        depth_enable: true,
        depth_write: true,
        depth_func: 2,
        stencil_read_mask: 0xff,
        stencil_write_mask: 0xff,
        ..Default::default()
    }
}

/// D3D11_TEXTURE_ADDRESS_MODE (1..=5) -> Metal.
fn address(a: u32) -> Option<AddressMode> {
    Some(match a {
        1 => AddressMode::Repeat,
        2 => AddressMode::MirrorRepeat,
        3 => AddressMode::ClampToEdge,
        4 => AddressMode::ClampToBorderColor,
        5 => AddressMode::MirrorClampToEdge,
        _ => return None,
    })
}

/// Why a D3D11_SAMPLER_DESC cannot be built (`Unsupported` = valid D3D, no Metal
/// equivalent).
#[derive(Debug, PartialEq, Eq)]
pub enum SamplerError {
    Bad(&'static str),
    Unsupported(&'static str),
}

/// D3D11_SAMPLER_DESC -> Metal sampler desc.
///
/// Metal border colours are transparent black, opaque black or opaque white; any other
/// D3D border colour maps to the nearest of those (alpha < 0.5 -> transparent black,
/// else by mean RGB).
pub fn sampler(d: &vmmate_gpucmd::cmd::SamplerDesc) -> Result<SamplerDesc, SamplerError> {
    use SamplerError::{Bad, Unsupported};
    let f = d.filter;
    // D3D11_FILTER bits: mip 0x1, mag 0x4, min 0x10, anisotropic 0x40, reduction 0x180.
    if f & !0x1d5 != 0 {
        return Err(Bad("sampler filter"));
    }
    let linear = |shift: u32| {
        if f >> shift & 1 != 0 {
            Filter::Linear
        } else {
            Filter::Nearest
        }
    };
    let aniso = f & 0x40 != 0;
    let mut out = SamplerDesc {
        min: linear(4),
        mag: linear(2),
        mip: if f & 1 != 0 {
            MipFilter::Linear
        } else {
            MipFilter::Nearest
        },
        ..SamplerDesc::default()
    };
    if aniso {
        // D3D anisotropic filtering implies linear min/mag/mip.
        (out.min, out.mag, out.mip) = (Filter::Linear, Filter::Linear, MipFilter::Linear);
        out.max_anisotropy = d.max_anisotropy.clamp(1, 16);
    }
    match f >> 7 & 3 {
        0 => {}
        1 => out.compare = Some(compare(d.comparison).ok_or(Bad("sampler comparison"))?),
        _ => return Err(Unsupported("minimum/maximum filter reduction")),
    }
    for (o, &a) in out.address.iter_mut().zip(&d.address) {
        *o = address(a).ok_or(Bad("sampler address mode"))?;
    }
    let floats = [d.mip_lod_bias, d.min_lod, d.max_lod];
    if floats.iter().chain(&d.border).any(|v| v.is_nan()) {
        return Err(Bad("sampler NaN"));
    }
    out.lod_min = d.min_lod.max(0.0);
    out.lod_max = d.max_lod.max(out.lod_min);
    out.lod_bias = d.mip_lod_bias.clamp(-16.0, 15.99);
    let [r, g, b, a] = d.border;
    out.border = if a < 0.5 {
        BorderColor::TransparentBlack
    } else if r + g + b >= 1.5 {
        BorderColor::OpaqueWhite
    } else {
        BorderColor::OpaqueBlack
    };
    Ok(out)
}

/// Index buffer format -> (Metal index type, bytes per index).
pub fn index_type(f: u32) -> Option<(IndexType, u32)> {
    match f {
        dxgi::R16_UINT => Some((IndexType::U16, 2)),
        dxgi::R32_UINT => Some((IndexType::U32, 4)),
        _ => None,
    }
}

/// Bytes per pixel of DXGI format `dxgi` in D3D's CPU layout, for a texture stored as
/// `metal` (they differ for depth + stencil: D24S8 is 4 bytes, stored as 8; and under
/// `VMMATE_GPU_LAZY_DEPTH=1`, D32S8X24 is 8 bytes in D3D even while stored lazily as
/// `Depth32Float`).
pub fn d3d_bytes_per_pixel(dxgi: u32, metal: PixelFormat) -> usize {
    match (metal.is_depth(), DsLayout::of(dxgi)) {
        (true, Some(l)) => l.bytes(),
        _ => metal.bytes_per_pixel(),
    }
}

/// D3D's CPU layout of a depth + stencil format (what Map, UpdateSubresource and
/// readback see). Metal stores both families as `Depth32Float_Stencil8`: a 32-bit float
/// depth aspect and an 8-bit stencil aspect, copied to and from buffers separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DsLayout {
    /// R24G8 family: one u32 per pixel, depth as 24-bit UNORM in bits 0-23, stencil in
    /// bits 24-31.
    D24S8,
    /// R32G8X24 family: 8 bytes per pixel, depth as f32, then stencil in the low byte of
    /// the second u32 (bits 8-31 unused, written 0).
    D32S8X24,
}

impl DsLayout {
    /// The layout of DXGI format `f` (any member of the two families).
    pub fn of(f: u32) -> Option<DsLayout> {
        match f {
            // R24G8_TYPELESS, D24_UNORM_S8_UINT, R24_UNORM_X8_TYPELESS, X24_TYPELESS_G8_UINT
            44..=47 => Some(DsLayout::D24S8),
            // R32G8X24_TYPELESS, D32_FLOAT_S8X24_UINT, R32_FLOAT_X8X24_TYPELESS,
            // X32_TYPELESS_G8X24_UINT
            19..=22 => Some(DsLayout::D32S8X24),
            _ => None,
        }
    }

    pub fn bytes(self) -> usize {
        match self {
            DsLayout::D24S8 => 4,
            DsLayout::D32S8X24 => 8,
        }
    }

    /// Writes one pixel (`out.len() >= self.bytes()`).
    pub fn pack(self, depth: f32, stencil: u8, out: &mut [u8]) {
        match self {
            DsLayout::D24S8 => {
                let v = unorm24(depth) | u32::from(stencil) << 24;
                out[..4].copy_from_slice(&v.to_le_bytes());
            }
            DsLayout::D32S8X24 => {
                out[..4].copy_from_slice(&depth.to_le_bytes());
                out[4..8].copy_from_slice(&u32::from(stencil).to_le_bytes());
            }
        }
    }

    /// Reads one pixel (`px.len() >= self.bytes()`): (depth, stencil).
    pub fn unpack(self, px: &[u8]) -> (f32, u8) {
        let word = |i: usize| u32::from_le_bytes([px[i], px[i + 1], px[i + 2], px[i + 3]]);
        match self {
            DsLayout::D24S8 => {
                let v = word(0);
                (from_unorm24(v), (v >> 24) as u8)
            }
            DsLayout::D32S8X24 => (f32::from_bits(word(0)), word(4) as u8),
        }
    }
}

/// Depth -> 24-bit UNORM as D3D stores it: clamped to [0, 1] (NaN -> 0), scaled by
/// 2^24 - 1 and rounded to nearest, ties to even (D3D11 functional spec, FLOAT -> UNORM).
/// The scaling is exact in f64, so this is the correctly rounded value. Metal keeps depth
/// as f32 (Apple GPUs have no 24-bit depth), which is at least as precise: depth tests
/// can differ from D24 hardware only between values less than one UNORM step apart, and
/// a value read back is what D24 hardware would have stored for the same f32 depth.
pub fn unorm24(d: f32) -> u32 {
    let d = if d.is_nan() { 0.0 } else { d.clamp(0.0, 1.0) };
    (f64::from(d) * 16_777_215.0).round_ties_even() as u32
}

/// 24-bit UNORM -> depth: `v / (2^24 - 1)` rounded to the nearest f32. Exact inverse of
/// [`unorm24`] for every 24-bit value (f32 has 24 significant bits; tested).
pub fn from_unorm24(v: u32) -> f32 {
    (f64::from(v & 0xff_ffff) / 16_777_215.0) as f32
}

/// The element class a shader reads a texture of this format as (Metal requires the
/// declared `texture<T>` type to match: float covers unorm/snorm).
pub fn component_class(f: PixelFormat) -> ComponentType {
    use PixelFormat::*;
    match f {
        R8Sint | Rg8Sint | R16Sint | Rg16Sint | R32Sint | Rg32Sint | Rgba8Sint | Rgba16Sint
        | Rgba32Sint => ComponentType::Sint,
        f if f.is_integer() => ComponentType::Uint,
        _ => ComponentType::Float,
    }
}

/// How one channel stores its value.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Chan {
    Unorm,
    Snorm,
    Uint,
    Sint,
    Float,
}

/// Channel kind and bit widths (logical R, G, B, A order) of colour formats UAVs can
/// have; None for depth, sRGB and packed float formats (not clearable bit-exactly).
fn channels(f: PixelFormat) -> Option<(Chan, &'static [u32])> {
    use PixelFormat::*;
    Some(match f {
        R8Unorm => (Chan::Unorm, &[8]),
        R8Uint => (Chan::Uint, &[8]),
        R8Snorm => (Chan::Snorm, &[8]),
        R8Sint => (Chan::Sint, &[8]),
        Rg8Snorm => (Chan::Snorm, &[8, 8]),
        Rg8Sint => (Chan::Sint, &[8, 8]),
        R16Snorm => (Chan::Snorm, &[16]),
        R16Sint => (Chan::Sint, &[16]),
        Rg16Snorm => (Chan::Snorm, &[16, 16]),
        Rg16Sint => (Chan::Sint, &[16, 16]),
        Rg32Sint => (Chan::Sint, &[32, 32]),
        Rgba16Snorm => (Chan::Snorm, &[16, 16, 16, 16]),
        Rgba16Sint => (Chan::Sint, &[16, 16, 16, 16]),
        Rgba8UnormSrgb => (Chan::Unorm, &[8, 8, 8, 8]),
        Rg8Unorm => (Chan::Unorm, &[8, 8]),
        Rg8Uint => (Chan::Uint, &[8, 8]),
        R16Unorm => (Chan::Unorm, &[16]),
        R16Uint => (Chan::Uint, &[16]),
        R16Float => (Chan::Float, &[16]),
        Rg16Unorm => (Chan::Unorm, &[16, 16]),
        Rg16Uint => (Chan::Uint, &[16, 16]),
        Rg16Float => (Chan::Float, &[16, 16]),
        R32Uint => (Chan::Uint, &[32]),
        R32Sint => (Chan::Sint, &[32]),
        R32Float => (Chan::Float, &[32]),
        Rgba8Unorm | Bgra8Unorm => (Chan::Unorm, &[8, 8, 8, 8]),
        Rgba8Snorm => (Chan::Snorm, &[8, 8, 8, 8]),
        Rgba8Uint => (Chan::Uint, &[8, 8, 8, 8]),
        Rgba8Sint => (Chan::Sint, &[8, 8, 8, 8]),
        Rgb10a2Unorm => (Chan::Unorm, &[10, 10, 10, 2]),
        Rg32Uint => (Chan::Uint, &[32, 32]),
        Rg32Float => (Chan::Float, &[32, 32]),
        Rgba16Unorm => (Chan::Unorm, &[16, 16, 16, 16]),
        Rgba16Uint => (Chan::Uint, &[16, 16, 16, 16]),
        Rgba16Float => (Chan::Float, &[16, 16, 16, 16]),
        Rgba32Uint => (Chan::Uint, &[32, 32, 32, 32]),
        Rgba32Sint => (Chan::Sint, &[32, 32, 32, 32]),
        Rgba32Float => (Chan::Float, &[32, 32, 32, 32]),
        _ => return None,
    })
}

fn mask(bits: u32) -> u64 {
    (1u64 << bits) - 1
}

/// IEEE half -> f32 (exact).
pub fn f16_to_f32(h: u16) -> f32 {
    let (s, e, m) = (
        (h >> 15) as u32,
        ((h >> 10) & 0x1f) as u32,
        (h & 0x3ff) as u32,
    );
    let bits = match (e, m) {
        (0, 0) => s << 31,
        (0, m) => {
            // subnormal: m * 2^-24
            let v = m as f32 * (1.0 / 16_777_216.0);
            return if s == 1 { -v } else { v };
        }
        (31, 0) => (s << 31) | 0x7f80_0000,
        (31, m) => (s << 31) | 0x7fc0_0000 | (m << 13),
        (e, m) => (s << 31) | ((e + 112) << 23) | (m << 13),
    };
    f32::from_bits(bits)
}

/// f32 -> IEEE half, round to nearest even (what GPUs store).
pub fn f32_to_f16(v: f32) -> u16 {
    let b = v.to_bits();
    let s = ((b >> 16) & 0x8000) as u16;
    let e = ((b >> 23) & 0xff) as i32;
    let m = b & 0x7f_ffff;
    if e == 255 {
        return s | 0x7c00 | if m != 0 { 0x200 } else { 0 };
    }
    let e = e - 127 + 15;
    if e >= 31 {
        return s | 0x7c00;
    }
    if e <= 0 {
        if e < -10 {
            return s;
        }
        let m = m | 0x80_0000;
        let shift = (14 - e) as u32;
        let half = m >> shift;
        let rem = m & ((1 << shift) - 1);
        let mid = 1 << (shift - 1);
        let round = rem > mid || (rem == mid && half & 1 == 1);
        return s | (half + u32::from(round)) as u16;
    }
    let half = ((e as u32) << 10) | (m >> 13);
    let rem = m & 0x1fff;
    let round = rem > 0x1000 || (rem == 0x1000 && half & 1 == 1);
    s | (half + u32::from(round)) as u16
}

/// The bits one channel stores for a UAV clear: `float` false = the low `bits` of `v`
/// (ClearUnorderedAccessViewUint, bit-exact); true = `v` as an f32 converted like a
/// shader write (ClearUnorderedAccessViewFloat; integer formats take the integral value).
fn channel_bits(kind: Chan, bits: u32, v: u32, float: bool) -> u64 {
    let m = mask(bits);
    if !float {
        return u64::from(v) & m;
    }
    let f = f32::from_bits(v);
    let f = if f.is_nan() { 0.0 } else { f };
    let max = m as f64;
    match kind {
        Chan::Unorm => (f64::from(f).clamp(0.0, 1.0) * max).round() as u64,
        Chan::Snorm => {
            let smax = (mask(bits - 1)) as f64;
            ((f64::from(f).clamp(-1.0, 1.0) * smax).round() as i64 as u64) & m
        }
        Chan::Uint => f64::from(f).trunc().clamp(0.0, max) as u64,
        Chan::Sint => {
            let lim = mask(bits - 1) as f64;
            (f64::from(f).trunc().clamp(-lim - 1.0, lim) as i64 as u64) & m
        }
        Chan::Float if bits == 16 => u64::from(f32_to_f16(f)),
        Chan::Float => u64::from(f.to_bits()),
    }
}

/// The DXGI formats stored as `f`, lowest number first (typeless ones included).
pub fn buffer_view_formats(f: PixelFormat) -> impl Iterator<Item = u32> {
    (1..=115).filter(move |&d| pixel_format(d) == Some(f))
}

/// One texel of `f` holding a UAV clear value (typed buffer clears), in memory order.
pub fn clear_texel(f: PixelFormat, values: [u32; 4], float: bool) -> Option<Vec<u8>> {
    let (kind, widths) = channels(f)?;
    let mut v: Vec<u64> = widths
        .iter()
        .zip(values)
        .map(|(&bits, x)| channel_bits(kind, bits, x, float))
        .collect();
    if f == PixelFormat::Bgra8Unorm {
        v.swap(0, 2);
    }
    if f == PixelFormat::Rgb10a2Unorm {
        let p = v[0] | v[1] << 10 | v[2] << 20 | v[3] << 30;
        return Some((p as u32).to_le_bytes().to_vec());
    }
    let mut out = Vec::with_capacity(f.bytes_per_pixel());
    for (x, &bits) in v.iter().zip(widths) {
        out.extend_from_slice(&x.to_le_bytes()[..bits as usize / 8]);
    }
    Some(out)
}

/// A render-pass clear colour that stores exactly what a UAV clear of `f` stores
/// (texture UAVs are cleared by a render pass: every texture can be a render target).
pub fn clear_color(f: PixelFormat, values: [u32; 4], float: bool) -> Option<[f64; 4]> {
    // packed small floats (R11G11B10: HDR targets Wicked Engine clears): the float clear's
    // values, or the uint clear's channel bits read as 11/11/10-bit floats
    if f == PixelFormat::Rg11b10Float {
        let small = |bits: u32, mbits: u32| {
            let (e, m) = (bits >> mbits & 31, bits & ((1 << mbits) - 1));
            let m = f64::from(m) / f64::from(1u32 << mbits);
            match e {
                0 => m * 2f64.powi(-14),
                31 if m == 0.0 => f64::INFINITY,
                31 => f64::NAN,
                e => (1.0 + m) * 2f64.powi(e as i32 - 15),
            }
        };
        return Some(if float {
            [
                f64::from(f32::from_bits(values[0])),
                f64::from(f32::from_bits(values[1])),
                f64::from(f32::from_bits(values[2])),
                1.0,
            ]
        } else {
            [
                small(values[0] & 0x7ff, 6),
                small(values[1] & 0x7ff, 6),
                small(values[2] & 0x3ff, 5),
                1.0,
            ]
        });
    }
    let (kind, widths) = channels(f)?;
    let mut out = [0.0f64, 0.0, 0.0, 1.0];
    for (i, &bits) in widths.iter().enumerate() {
        let x = channel_bits(kind, bits, values[i], float);
        out[i] = match kind {
            Chan::Unorm => x as f64 / mask(bits) as f64,
            Chan::Snorm => {
                let s = ((x << (64 - bits)) as i64) >> (64 - bits);
                (s as f64 / mask(bits - 1) as f64).max(-1.0)
            }
            Chan::Uint => x as f64,
            Chan::Sint => (((x << (64 - bits)) as i64) >> (64 - bits)) as f64,
            Chan::Float if bits == 16 => f64::from(f16_to_f32(x as u16)),
            Chan::Float => f64::from(f32::from_bits(x as u32)),
        };
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uav_clear_values_store_d3d_bits() {
        use PixelFormat::*;
        let u = |f, v| clear_texel(f, v, false).unwrap();
        let fl = |f, v: [f32; 4]| clear_texel(f, v.map(f32::to_bits), true).unwrap();
        assert_eq!(
            u(R32Uint, [0xdead_beef, 1, 2, 3]),
            0xdead_beefu32.to_le_bytes()
        );
        assert_eq!(u(Rgba8Uint, [0x1ff, 2, 3, 4]), [0xff, 2, 3, 4]);
        assert_eq!(u(Bgra8Unorm, [1, 2, 3, 4]), [3, 2, 1, 4]);
        assert_eq!(u(R16Float, [0x3c00, 0, 0, 0]), [0x00, 0x3c]);
        assert_eq!(
            u(Rgb10a2Unorm, [0x3ff, 0, 1, 3]),
            (0x3ffu32 | 1 << 20 | 3 << 30).to_le_bytes()
        );
        assert_eq!(fl(Rgba8Unorm, [1.0, 0.5, 0.0, 2.0]), [255, 128, 0, 255]);
        assert_eq!(u(R16Sint, [0xffff_fffe, 0, 0, 0]), [0xfe, 0xff]);
        assert_eq!(
            clear_color(
                Rg11b10Float,
                [1.5f32.to_bits(), 0, 2.0f32.to_bits(), 0],
                true
            ),
            Some([1.5, 0.0, 2.0, 1.0])
        );
        // exponent 31: infinity with a zero mantissa, NaN otherwise
        let c = clear_color(Rg11b10Float, [31 << 6, 31 << 6 | 1, 31 << 5 | 3, 0], false);
        let c = c.expect("R11G11B10 clears");
        assert!(c[0].is_infinite() && c[1].is_nan() && c[2].is_nan());
        // 1.0 as an 11-bit float: exponent 15, mantissa 0
        assert_eq!(
            clear_color(Rg11b10Float, [15 << 6, 0, 15 << 5, 0], false),
            Some([1.0, 0.0, 1.0, 1.0])
        );
        assert_eq!(
            fl(Rgba8Snorm, [-1.0, 1.0, 0.0, -0.5]),
            [0x81, 0x7f, 0, 0xc0]
        );
        assert_eq!(fl(R32Uint, [235.7, 0.0, 0.0, 0.0]), 235u32.to_le_bytes());
        assert_eq!(fl(R32Sint, [-3.9, 0.0, 0.0, 0.0]), (-3i32).to_le_bytes());
        assert_eq!(fl(R16Float, [1.0, 0.0, 0.0, 0.0]), [0x00, 0x3c]);
        assert_eq!(fl(Rgba32Float, [0.25, 1.5, -2.0, 7.0]).len(), 16);
        assert!(clear_texel(Rg11b10Float, [0; 4], true).is_none());
        assert!(clear_texel(Depth32Float, [0; 4], true).is_none());
        // render-pass colours that encode to the same bits
        assert_eq!(
            clear_color(Rgba8Unorm, [255, 128, 0, 1], false),
            Some([1.0, 128.0 / 255.0, 0.0, 1.0 / 255.0])
        );
        assert_eq!(
            clear_color(R32Uint, [0xdead_beef, 0, 0, 0], false),
            Some([f64::from(0xdead_beefu32), 0.0, 0.0, 1.0])
        );
        assert_eq!(
            clear_color(R32Sint, [u32::MAX, 0, 0, 0], false),
            Some([-1.0, 0.0, 0.0, 1.0])
        );
        assert_eq!(
            clear_color(R32Float, [0.5f32.to_bits(), 0, 0, 0], true),
            Some([0.5, 0.0, 0.0, 1.0])
        );
        for h in [
            0u16, 0x3c00, 0xbc00, 0x7bff, 0x0001, 0x03ff, 0x0400, 0x7c00, 0x3555,
        ] {
            assert_eq!(f32_to_f16(f16_to_f32(h)), h, "{h:#x}");
        }
        assert_eq!(f32_to_f16(65520.0), 0x7c00);
        assert_eq!(f32_to_f16(1.0 + 1.0 / 2048.0), 0x3c00, "ties to even");
    }

    /// Every 24-bit value survives unorm24 -> f32 -> unorm24; known points are exact.
    #[test]
    fn unorm24_round_trips_every_value() {
        for v in 0..1u32 << 24 {
            assert_eq!(unorm24(from_unorm24(v)), v, "{v:#x}");
        }
        assert_eq!(unorm24(0.0), 0);
        assert_eq!(unorm24(1.0), 0xff_ffff);
        assert_eq!(unorm24(0.5), 0x80_0000); // 8388607.5 -> ties to even 8388608
        assert_eq!(unorm24(0.25), 0x40_0000); // 4194303.75
        assert_eq!(unorm24(-1.0), 0);
        assert_eq!(unorm24(2.0), 0xff_ffff);
        assert_eq!(unorm24(f32::NAN), 0);
    }

    #[test]
    fn depth_stencil_layouts_pack_like_d3d() {
        let mut px = [0xee; 8];
        DsLayout::D24S8.pack(0.25, 0x7f, &mut px);
        assert_eq!(px[..4], [0x00, 0x00, 0x40, 0x7f]);
        assert_eq!(DsLayout::D24S8.unpack(&px), (from_unorm24(0x40_0000), 0x7f));
        DsLayout::D32S8X24.pack(0.3, 0xab, &mut px);
        assert_eq!(px[..4], 0.3f32.to_le_bytes());
        assert_eq!(px[4..], [0xab, 0, 0, 0]);
        assert_eq!(DsLayout::D32S8X24.unpack(&px), (0.3, 0xab));
        assert_eq!(
            (DsLayout::of(45), DsLayout::of(20), DsLayout::of(40)),
            (Some(DsLayout::D24S8), Some(DsLayout::D32S8X24), None)
        );
        // Lazy Depth32Float backing still reports D3D's CPU layout stride for D24S8 & D32S8X24.
        assert_eq!(
            d3d_bytes_per_pixel(dxgi::D24_UNORM_S8_UINT, PixelFormat::Depth32Float),
            4
        );
        assert_eq!(
            d3d_bytes_per_pixel(dxgi::D32_FLOAT_S8X24_UINT, PixelFormat::Depth32Float),
            8
        );
        assert_eq!(
            d3d_bytes_per_pixel(dxgi::D32_FLOAT, PixelFormat::Depth32Float),
            4
        );
    }
}
