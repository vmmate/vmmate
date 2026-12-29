//! DXGI format sizes (formats as raw `DXGI_FORMAT` values).

/// Bytes per element and block size (1 for uncompressed, 4 for BC formats).
pub fn format_info(f: u32) -> (u32, u32) {
    match f {
        1..=4 => (16, 1),                       // R32G32B32A32_*
        5..=8 => (12, 1),                       // R32G32B32_* (typeless included)
        9..=22 => (8, 1),                       // R16G16B16A16_*, R32G32_*, R32G8X24_*
        23..=47 => (4, 1),                      // 32-bit formats incl. D24S8, R32
        48..=59 => (2, 1),                      // 16-bit formats
        60..=66 => (1, 1),                      // 8-bit formats
        70..=72 | 79..=81 => (8, 4),            // BC1, BC4
        73..=78 | 82..=84 | 94..=99 => (16, 4), // BC2, BC3, BC5, BC6H, BC7
        85 | 86 => (2, 1),                      // B5G6R5, B5G5R5A1
        87..=93 => (4, 1),                      // B8G8R8A8/X8 (+ SRGB)
        115 => (2, 1),                          // B4G4R4A4
        _ => (4, 1),
    }
}

/// `D3D11_FORMAT_SUPPORT` bits (raw values; this module is platform independent).
pub mod support {
    pub const BUFFER: u32 = 0x1;
    pub const IA_VERTEX_BUFFER: u32 = 0x2;
    pub const IA_INDEX_BUFFER: u32 = 0x4;
    pub const TEXTURE1D: u32 = 0x10;
    pub const TEXTURE2D: u32 = 0x20;
    pub const TEXTURE3D: u32 = 0x40;
    pub const TEXTURECUBE: u32 = 0x80;
    pub const SHADER_LOAD: u32 = 0x100;
    pub const SHADER_SAMPLE: u32 = 0x200;
    pub const SHADER_SAMPLE_COMPARISON: u32 = 0x400;
    pub const MIP: u32 = 0x1000;
    pub const MIP_AUTOGEN: u32 = 0x2000;
    pub const RENDER_TARGET: u32 = 0x4000;
    pub const BLENDABLE: u32 = 0x8000;
    pub const DEPTH_STENCIL: u32 = 0x1_0000;
    pub const CPU_LOCKABLE: u32 = 0x2_0000;
    pub const MULTISAMPLE_RESOLVE: u32 = 0x4_0000;
    pub const DISPLAY: u32 = 0x8_0000;
    pub const CAST_WITHIN_BIT_LAYOUT: u32 = 0x10_0000;
    pub const MULTISAMPLE_RENDERTARGET: u32 = 0x20_0000;
    pub const MULTISAMPLE_LOAD: u32 = 0x40_0000;
    pub const SHADER_GATHER: u32 = 0x80_0000;
    pub const BACK_BUFFER_CAST: u32 = 0x100_0000;
    pub const TYPED_UNORDERED_ACCESS_VIEW: u32 = 0x200_0000;
    pub const SHADER_GATHER_COMPARISON: u32 = 0x400_0000;
}

/// How a DXGI format can be used on VMMate's executor (Metal on Apple GPUs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// Colour format the executor creates, renders to and samples. `int`: integer data
    /// (no filtering, blending or resolve).
    Colour { int: bool },
    /// A typeless family: textures of it can be created (its typed members are viewed).
    Typeless,
    /// Depth (+ stencil) format.
    Depth,
    /// Read through views of depth textures only (R24_UNORM_X8_TYPELESS & co).
    DepthView,
    /// Sampled and loaded only, never rendered to: the BC1-BC7 block formats (their
    /// typeless members too), A8_UNORM and R9G9B9E5_SHAREDEXP.
    Sampled,
    /// Packed 16-bit formats (B5G6R5, B5G5R5A1, B4G4R4A4): sampled and loaded only, never
    /// rendered to (ANGLE picks them only when they also render, so it keeps emulating them).
    Packed16,
    /// Not a texture format the executor can create.
    None,
}

fn class(f: u32) -> Class {
    match f {
        // R32G32B32A32 / R16G16B16A16 / R32G32 / R8G8B8A8 / R16G16 / R32 / R8G8 / R16 /
        // R8 float, unorm and snorm members; R10G10B10A2_UNORM, R11G11B10_FLOAT; BGRA/X8
        2 | 10 | 11 | 16 | 24 | 26 | 28 | 29 | 31 | 34 | 35 | 41 | 49 | 54 | 56 | 61 | 87 | 88
        | 91 | 93 => Class::Colour { int: false },
        // snorm members of R16G16B16A16 / R16G16 / R8G8 / R16 / R8
        13 | 37 | 51 | 58 | 63 => Class::Colour { int: false },
        3 | 4 | 12 | 17 | 30 | 32 | 36 | 42 | 43 | 50 | 57 | 62 => Class::Colour { int: true },
        // sint members, R32G32_SINT and R10G10B10A2_UINT
        14 | 18 | 25 | 38 | 52 | 59 | 64 => Class::Colour { int: true },
        65 | 67 | 70..=84 | 94..=99 => Class::Sampled,
        85 | 86 | 115 => Class::Packed16,
        1 | 9 | 15 | 23 | 27 | 33 | 39 | 48 | 53 | 60 | 90 | 92 => Class::Typeless,
        19 | 44 => Class::Typeless,
        20 | 40 | 45 | 55 => Class::Depth,
        21 | 46 => Class::DepthView,
        _ => Class::None,
    }
}

/// Bytes per component of a format (packed 10/11-bit formats count as 4).
pub fn component_bytes(f: u32) -> u32 {
    match f {
        1..=8 | 15..=26 | 39..=47 => 4,
        9..=14 | 33..=38 | 53..=59 => 2,
        _ => 1,
    }
}

/// [`format_support`] as a device of feature level `level` (D3D_FEATURE_LEVEL value)
/// advertises it: below 10.0 no buffers, comparison sampling or typed UAVs, below 10.1 no
/// gathers.
pub fn format_support_at(f: u32, level: u32) -> u32 {
    format_support_with(f, level, a8_as_r8())
}

/// [`format_support_at`] with the A8 switch given: A8_UNORM stored as R8 ([`a8_as_r8`]) is a
/// blendable render target from feature level 10.0 on, as on Windows (9.x devices render no A8;
/// no MSAA: A8 MSAA stays refused). Typed UAVs of A8 are not advertised: R8 storage takes a
/// store's red component where D3D stores its alpha (exact only for a replicated scalar store,
/// docs/designs/d3d11-a8.md), though textures with the UAV bind flag are still created.
fn format_support_with(f: u32, level: u32, a8_r8: bool) -> u32 {
    use support::*;
    let mut s = format_support(f);
    if a8_r8 && f == A8_UNORM && level >= 0xa000 {
        s |= RENDER_TARGET | BLENDABLE;
    }
    if level < 0xa000 {
        s &= !(BUFFER | SHADER_SAMPLE_COMPARISON | TYPED_UNORDERED_ACCESS_VIEW);
    }
    if level < 0xa100 {
        s &= !(SHADER_GATHER | SHADER_GATHER_COMPARISON);
    }
    s
}

/// `VMMATE_D3D_PACKED16=0`: report packed 16-bit formats (B5G6R5, B5G5R5A1, B4G4R4A4) as
/// unsupported (0), as before. Read once per process.
pub fn packed16() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::allon::on("VMMATE_D3D_PACKED16"))
}

/// `ID3D11Device::CheckFormatSupport` for VMMate's executor: only what it really creates
/// and draws with (ANGLE builds its GL format caps from these answers, and Skia then
/// decides which formats it can render to). 0 = not supported (E_FAIL to the app).
pub fn format_support(f: u32) -> u32 {
    format_support_packed16(f, packed16())
}

/// [`format_support`] with the [`packed16`] switch given.
pub(crate) fn format_support_packed16(f: u32, packed16: bool) -> u32 {
    use support::*;
    let texture = TEXTURE1D | TEXTURE2D | TEXTURE3D | TEXTURECUBE | MIP | CPU_LOCKABLE;
    let msaa = MULTISAMPLE_RENDERTARGET | MULTISAMPLE_LOAD;
    let mut s = match class(f) {
        Class::Colour { int } => {
            let mut s = texture | BUFFER | SHADER_LOAD | RENDER_TARGET | msaa;
            if !int {
                s |= SHADER_SAMPLE | SHADER_GATHER | BLENDABLE | MIP_AUTOGEN;
                // Metal resolves no 32-bit-per-channel float format on Apple GPUs.
                if !matches!(f, 2 | 16 | 41) {
                    s |= MULTISAMPLE_RESOLVE;
                }
            }
            s | CAST_WITHIN_BIT_LAYOUT
        }
        Class::Typeless => {
            let mut s = texture | BUFFER | CAST_WITHIN_BIT_LAYOUT;
            if matches!(f, 19 | 44) {
                s &= !TEXTURE3D;
            }
            s
        }
        Class::Depth => TEXTURE1D | TEXTURE2D | TEXTURECUBE | MIP | DEPTH_STENCIL | msaa,
        Class::Sampled => {
            let mut s =
                TEXTURE2D | TEXTURE3D | TEXTURECUBE | MIP | CPU_LOCKABLE | CAST_WITHIN_BIT_LAYOUT;
            if matches!(f, 65 | 67) {
                s |= TEXTURE1D;
            }
            // Typeless BC families are created and viewed, not sampled themselves.
            if !matches!(f, 70 | 73 | 76 | 79 | 82 | 94 | 97) {
                s |= SHADER_LOAD | SHADER_SAMPLE;
            }
            s
        }
        Class::Packed16 => {
            if packed16 {
                TEXTURE1D
                    | TEXTURE2D
                    | TEXTURE3D
                    | TEXTURECUBE
                    | MIP
                    | CPU_LOCKABLE
                    | SHADER_LOAD
                    | SHADER_SAMPLE
                    | SHADER_GATHER
            } else {
                0
            }
        }
        Class::DepthView => {
            TEXTURE1D
                | TEXTURE2D
                | TEXTURECUBE
                | MIP
                | SHADER_LOAD
                | SHADER_SAMPLE
                | SHADER_SAMPLE_COMPARISON
                | SHADER_GATHER
                | SHADER_GATHER_COMPARISON
                | MULTISAMPLE_LOAD
        }
        Class::None => 0,
    };
    // NV12 / P010 (crate::planar): two plane textures, sampled, loaded, rendered to through
    // plane views, mapped when staging. No mips, no UAVs (not implemented).
    if crate::planar::is_planar(f) {
        return TEXTURE2D | SHADER_LOAD | SHADER_SAMPLE | RENDER_TARGET | CPU_LOCKABLE;
    }
    // Depth read as colour (R32_FLOAT / R16_UNORM views of depth textures) compares too.
    if matches!(f, 41 | 56) {
        s |= SHADER_SAMPLE_COMPARISON | SHADER_GATHER_COMPARISON;
    }
    // Swap chain formats.
    if matches!(f, 10 | 24 | 28 | 29 | 87 | 91) {
        s |= DISPLAY | BACK_BUFFER_CAST;
    }
    // Input assembler: the executor's vertex formats and the two index formats.
    if matches!(
        f,
        2 | 3
            | 4
            | 6
            | 7
            | 8
            | 10..=14
            | 16..=18
            | 24
            | 26
            | 28
            | 30..=32
            | 34..=38
            | 41..=43
            | 49..=52
            | 54
            | 56..=59
            | 61..=64
            | 87
    ) {
        s |= IA_VERTEX_BUFFER;
    }
    if matches!(f, 42 | 57) {
        s |= IA_INDEX_BUFFER;
    }
    if typed_uav(f) {
        s |= TYPED_UNORDERED_ACCESS_VIEW;
    }
    s
}

/// Colour formats the executor binds as typed UAVs (read-write textures / texture
/// buffers): not sRGB, BGRX or packed float. B8G8R8A8_UNORM is optional for typed UAVs in
/// D3D11.0, but the drivers of every vendor offer it and Metal writes bgra8Unorm on all Apple
/// GPUs; FFXIV Dawntrail's DX11 client creates such a texture and stays black when it is
/// refused (2026-10-20). Store only: no typed loads of it (`format_support2`).
/// vmmate-dxbc declares a typed UAV `access::read_write` only when the shader both loads (or
/// runs atomics on) and stores it; store-only slots are `access::write`, which every format
/// here supports, since Metal's read-write tiers do not list bgra8Unorm, RG8/RG16/RG32 or
/// RGB10A2 (`UavAccess`, 2026-10-20). Typed loads of those formats stay unsupported, as
/// `format_support2` reports.
/// Typed UAV stores: colour formats except sRGB and the X8 / BGRA-sRGB members. R11G11B10_FLOAT
/// is in (D3D11's required typed-UAV list; Metal's RG11B10Float is writable on every Apple GPU
/// family; Wicked Engine's HDR targets are such UAVs).
fn typed_uav(f: u32) -> bool {
    matches!(class(f), Class::Colour { .. }) && !matches!(f, 29 | 88 | 91 | 93)
}

/// `CheckFeatureSupport(D3D11_FEATURE_FORMAT_SUPPORT2)`: typed UAV stores for every
/// typed-UAV format, loads for the 32-bit single-channel ones (D3D11.0's guarantee),
/// and every atomic on R32_UINT / R32_SINT. A8_UNORM takes none, with [`a8_as_r8`] on too
/// ([`format_support_with`]). The D3D11 and D3D12 answer.
pub fn format_support2(f: u32) -> u32 {
    const ATOMICS: u32 = 0x3f; // add, bitwise, compare-store/exchange, exchange, min/max
    const LOAD: u32 = 0x40;
    const STORE: u32 = 0x80;
    match f {
        42 | 43 => ATOMICS | LOAD | STORE,
        41 => LOAD | STORE,
        f if typed_uav(f) => STORE,
        _ => 0,
    }
}

/// `CheckMultisampleQualityLevels`: Apple GPUs render 1, 2 and 4 samples (8 is refused
/// by `supportsTextureSampleCount:`), one quality level each, for every format
/// that renders or is a depth format.
pub fn msaa_quality_levels(f: u32, count: u32) -> u32 {
    let renders = format_support(f) & (support::RENDER_TARGET | support::DEPTH_STENCIL) != 0;
    u32::from(renders && matches!(count, 1 | 2 | 4))
}

/// [`msaa_quality_levels`] as a device of feature level `level` answers it: A8_UNORM stored as
/// R8 ([`a8_as_r8`]) renders with one sample only, where [`format_support_at`] advertises its
/// render target (ANGLE builds its sample counts from this answer).
pub fn msaa_quality_levels_at(f: u32, count: u32, level: u32) -> u32 {
    msaa_quality_levels_with(f, count, level, a8_as_r8())
}

fn msaa_quality_levels_with(f: u32, count: u32, level: u32, a8_r8: bool) -> u32 {
    if f == A8_UNORM && format_support_with(f, level, a8_r8) & support::RENDER_TARGET != 0 {
        return u32::from(count == 1);
    }
    msaa_quality_levels(f, count)
}

/// Bytes of one row of blocks of a `width`-texel-wide image.
pub fn row_pitch(f: u32, width: u32) -> u32 {
    let (bytes, block) = format_info(f);
    width.div_ceil(block).max(1) * bytes
}

/// Rows of blocks of a `height`-texel-tall image.
pub fn row_count(f: u32, height: u32) -> u32 {
    height.div_ceil(format_info(f).1).max(1)
}

/// The exact tight byte footprint D3D11 lets an app promise for a `width` × `height` × `depth`
/// subresource or update box of DXGI format `format`, with rows `row_pitch` bytes apart
/// (0 = tight row) and slices `depth_pitch` bytes apart (0 = `row_pitch * rows`).
///
/// The last row is tight (`row_bytes`, not `row_pitch`) and the last slice is tight
/// (`(rows - 1) * row_pitch + row_bytes`, not `depth_pitch`). Any zero dimension yields 0.
pub fn tight_footprint(
    format: u32,
    width: u32,
    height: u32,
    depth: u32,
    row_pitch: usize,
    depth_pitch: usize,
) -> usize {
    if width == 0 || height == 0 || depth == 0 {
        return 0;
    }
    let (block_bytes, block) = format_info(format);
    let blk = block.max(1) as usize;
    let row_bytes = (width as usize).div_ceil(blk) * (block_bytes as usize);
    let rows = (height as usize).div_ceil(blk);
    let slices = depth as usize;
    let rp = if row_pitch == 0 { row_bytes } else { row_pitch };
    let dp = if depth_pitch == 0 {
        rp.saturating_mul(rows)
    } else {
        depth_pitch
    };
    (slices - 1)
        .saturating_mul(dp)
        .saturating_add((rows - 1).saturating_mul(rp))
        .saturating_add(row_bytes)
}

/// Validated box dimensions `[width, height, depth]` for `UpdateSubresource` on a texture
/// subresource of `extent` (`[width, height, depth]`), `block` texels per block (4 for BC,
/// else 1), and `three_d` (true for Texture3D). `None` if `dst_box` is out of bounds or empty
/// on any axis (D3D11 drops the call without reading `pSrcData`).
pub fn update_box_dims(
    extent: [u32; 3],
    block: u32,
    three_d: bool,
    dst_box: Option<[u32; 6]>,
) -> Option<[u32; 3]> {
    let Some([left, top, front, right, bottom, back]) = dst_box else {
        return (extent[0] > 0 && extent[1] > 0 && extent[2] > 0).then_some(extent);
    };
    let blk = block.max(1);
    if right > extent[0].next_multiple_of(blk)
        || bottom > extent[1].next_multiple_of(blk)
        || back > extent[2]
    {
        return None;
    }
    if left >= right || top >= bottom || front >= back {
        return None;
    }
    let d = if three_d { back - front } else { 1 };
    Some([right - left, bottom - top, d])
}

/// Tight byte length `UpdateSubresource` may read from `pSrcData` for a texture subresource
/// of `format` and `extent` (`[width, height, depth]`); 0 when `dst_box` is out of bounds
/// or empty on any axis.
pub fn update_box_footprint(
    format: u32,
    extent: [u32; 3],
    three_d: bool,
    dst_box: Option<[u32; 6]>,
    row_pitch: u32,
    depth_pitch: u32,
) -> usize {
    let block = format_info(format).1;
    let Some([w, h, d]) = update_box_dims(extent, block, three_d, dst_box) else {
        return 0;
    };
    tight_footprint(format, w, h, d, row_pitch as usize, depth_pitch as usize)
}

/// Validated `[left, right)` byte range for `UpdateSubresource` on a buffer of `byte_width`
/// bytes; `None` if the box is empty on any axis (including `top >= bottom` or `front >= back`).
pub fn update_buffer_range(byte_width: u32, dst_box: Option<[u32; 6]>) -> Option<(usize, usize)> {
    let size = byte_width as usize;
    let (l, r) = match dst_box {
        Some([left, top, front, right, bottom, back]) => {
            if top >= bottom || front >= back {
                return None;
            }
            (left as usize, (right as usize).min(size))
        }
        None => (0, size),
    };
    (l < r).then_some((l, r))
}

/// `D3D11_APPEND_ALIGNED_ELEMENT`.
pub const APPEND_ALIGNED: u32 = 0xffff_ffff;

/// Resolves `D3D11_APPEND_ALIGNED_ELEMENT` offsets of input elements given as
/// (input slot, format, aligned byte offset), in place: an appended element starts where
/// the previous element of the same slot ended.
pub fn resolve_input_offsets(elems: &mut [(u32, u32, u32)]) {
    let mut next = [0u32; 32];
    for (slot, fmt, off) in elems.iter_mut() {
        let s = (*slot as usize).min(next.len() - 1);
        if *off == APPEND_ALIGNED {
            // "appended" elements are aligned to their component size (at most 4)
            *off = next[s].next_multiple_of(component_bytes(*fmt).clamp(1, 4));
        }
        next[s] = off.saturating_add(format_info(*fmt).0);
    }
}

/// Fill `buf` with copies of `texel`: write one, then double the filled prefix with
/// `copy_within` (O(log n) large memcpys instead of one tiny copy per pixel).
pub fn fill_repeating(buf: &mut [u8], texel: &[u8]) {
    let n = buf.len() - buf.len() % texel.len();
    if n == 0 {
        return;
    }
    buf[..texel.len()].copy_from_slice(texel);
    let mut filled = texel.len();
    while filled < n {
        let len = filled.min(n - filled);
        buf.copy_within(..len, filled);
        filled += len;
    }
}

/// `VMMATE_D3D_A8_R8`: A8_UNORM textures are
/// stored as R8_UNORM, so they can be render targets and UAVs (Metal's A8Unorm is sampled only:
/// no writes, no render target on any Apple GPU). Shader resource views are A8Unorm views of the
/// R8 texture (they sample, filter and take border colours as a native A8 texture), clears take
/// the alpha value. Some D3D11 apps create A8_UNORM SRV | RTV | UAV textures and fail when that
/// is refused. Default on ([`A8_R8_DEFAULT`]); read once per process.
pub fn a8_as_r8() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| a8_switch(vmmate_brand::var("VMMATE_D3D_A8_R8").ok().as_deref()))
}

/// [`a8_as_r8`] when the switch is unset or holds an ignored value.
const A8_R8_DEFAULT: bool = true;

/// `0` off (A8_UNORM stays Metal's sampled-only A8Unorm), `1` on, anything else (unset
/// included) [`A8_R8_DEFAULT`]: the reading the controller's digit forward gives too.
fn a8_switch(v: Option<&str>) -> bool {
    match v {
        Some("0") => false,
        Some("1") => true,
        _ => A8_R8_DEFAULT,
    }
}

/// `VMMATE_D3D_A8_ABLATE=1`, test only (the render-evidence harness, docs/designs/d3d11-a8.md):
/// every A8_UNORM texture shader resource view reads alpha 1 wherever it would read the texel's
/// alpha ([`a8_ablated_swizzle`]), so a render pair can show which pixels the A8 route draws.
/// Nothing else changes. Off unless `1`; read once per process.
pub fn a8_ablate() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| ablate_switch(vmmate_brand::var("VMMATE_D3D_A8_ABLATE").ok().as_deref()))
}

fn ablate_switch(v: Option<&str>) -> bool {
    v == Some("1")
}

/// An ablated A8 view's component mapping ([`a8_ablate`]): the app's `app` with every alpha
/// selector reading 1.
pub fn a8_ablated_swizzle(app: [u8; 4]) -> [u8; 4] {
    use vmmate_gpucmd::cmd::swizzle::{ALPHA, ONE};
    app.map(|s| if s == ALPHA { ONE } else { s })
}

/// DXGI_FORMAT_A8_UNORM / DXGI_FORMAT_R8_UNORM.
pub const A8_UNORM: u32 = 65;
pub const R8_UNORM: u32 = 61;

/// The format the executor stores a texture (or texture view) of `f` as: R8_UNORM for
/// A8_UNORM when `a8_r8` ([`a8_as_r8`]), else `f`.
pub fn stored_format(f: u32, a8_r8: bool) -> u32 {
    if a8_r8 && f == A8_UNORM { R8_UNORM } else { f }
}

/// A clear of an A8_UNORM view stored as R8 ([`a8_as_r8`]): D3D writes the alpha value,
/// the R8 texture takes the first.
pub fn a8_clear<T: Copy>(c: [T; 4]) -> [T; 4] {
    [c[3]; 4]
}

#[cfg(test)]
mod tests {
    use super::support::*;
    use super::{format_support, msaa_quality_levels};

    #[test]
    fn colour_formats_render_blend_and_multisample() {
        for f in [28, 29, 87, 91, 10, 24, 61, 49] {
            let s = format_support(f);
            for bit in [
                TEXTURE2D,
                TEXTURECUBE,
                RENDER_TARGET,
                BLENDABLE,
                SHADER_SAMPLE,
            ] {
                assert_ne!(s & bit, 0, "format {f} bit {bit:#x}");
            }
            assert_ne!(s & MULTISAMPLE_RENDERTARGET, 0, "format {f}");
            assert_eq!(msaa_quality_levels(f, 1), 1);
            assert_eq!(msaa_quality_levels(f, 4), 1);
            assert_eq!(msaa_quality_levels(f, 8), 0, "Apple GPUs have no 8x");
        }
        // BGRA and RGBA8 are swap chain formats.
        assert_ne!(format_support(87) & DISPLAY, 0);
    }

    #[test]
    fn bgra8_takes_typed_uav_stores_srgb_and_bgrx_do_not() {
        assert_ne!(format_support(87) & TYPED_UNORDERED_ACCESS_VIEW, 0);
        assert_eq!(
            super::format_support2(87),
            0x80,
            "store only, no typed load"
        );
        for f in [88, 91, 93] {
            assert_eq!(
                format_support(f) & TYPED_UNORDERED_ACCESS_VIEW,
                0,
                "format {f}"
            );
            assert_eq!(super::format_support2(f), 0, "format {f}");
        }
        // below feature level 10.0: no typed UAVs at all
        assert_eq!(
            super::format_support_at(87, 0x9300) & TYPED_UNORDERED_ACCESS_VIEW,
            0
        );
    }

    #[test]
    fn integer_and_depth_formats_are_honest() {
        let u = format_support(30); // R8G8B8A8_UINT
        assert_ne!(u & RENDER_TARGET, 0);
        assert_eq!(u & (BLENDABLE | SHADER_SAMPLE | MULTISAMPLE_RESOLVE), 0);
        let d = format_support(45); // D24_UNORM_S8_UINT
        assert_ne!(d & DEPTH_STENCIL, 0);
        assert_eq!(d & RENDER_TARGET, 0);
        assert_eq!(msaa_quality_levels(45, 4), 1);
        assert_eq!(format_support(57) & IA_INDEX_BUFFER, IA_INDEX_BUFFER); // R16_UINT
    }

    #[test]
    fn block_and_alpha_formats_are_sampled_never_rendered() {
        for f in [65, 71, 72, 74, 77, 80, 81, 83, 84, 95, 96, 98, 99] {
            let s = format_support(f);
            assert_ne!(s & TEXTURE2D, 0, "format {f}");
            assert_ne!(s & SHADER_SAMPLE, 0, "format {f}");
            assert_eq!(
                s & (RENDER_TARGET | MULTISAMPLE_RENDERTARGET),
                0,
                "format {f}"
            );
            assert_eq!(msaa_quality_levels(f, 1), 0, "format {f}");
        }
        assert_eq!(format_support(70) & SHADER_SAMPLE, 0); // BC1_TYPELESS
        assert_ne!(format_support(70) & TEXTURE2D, 0);
    }

    #[test]
    fn formats_the_executor_lacks_are_unsupported() {
        let want_packed16 = TEXTURE1D
            | TEXTURE2D
            | TEXTURE3D
            | TEXTURECUBE
            | MIP
            | CPU_LOCKABLE
            | SHADER_LOAD
            | SHADER_SAMPLE
            | SHADER_GATHER;
        for f in [85, 86, 115] {
            let on = super::format_support_packed16(f, true);
            assert_eq!(on, want_packed16, "format {f}");
            assert_eq!(
                on & (RENDER_TARGET
                    | BLENDABLE
                    | TYPED_UNORDERED_ACCESS_VIEW
                    | MULTISAMPLE_RENDERTARGET
                    | MULTISAMPLE_LOAD
                    | BUFFER),
                0,
                "format {f}"
            );
            assert_eq!(super::format_support_packed16(f, false), 0, "format {f}");
            assert_eq!(msaa_quality_levels(f, 1), 0, "format {f}");
        }
        for f in [0, 66, 68, 69, 89, 107] {
            assert_eq!(format_support(f), 0, "format {f}");
            assert_eq!(msaa_quality_levels(f, 1), 0, "format {f}");
        }
        for f in [65, 67] {
            let s = format_support(f);
            assert_ne!(s & TEXTURE1D, 0, "format {f}");
            assert_ne!(s & TEXTURE3D, 0, "format {f}");
        }
        for f in (70..=84).chain(94..=99) {
            let s = format_support(f);
            assert_eq!(s & TEXTURE1D, 0, "BC format {f}");
            assert_ne!(s & TEXTURE3D, 0, "BC format {f}");
        }
        for f in [19, 20, 21, 40, 44, 45, 46, 55] {
            let s = format_support(f);
            assert_ne!(s & TEXTURE1D, 0, "depth format {f}");
            assert_eq!(s & TEXTURE3D, 0, "depth format {f}");
        }
        for f in [39, 53] {
            assert_ne!(format_support(f) & TEXTURE3D, 0, "format {f}");
        }
    }

    #[test]
    fn a8_check_format_support_advertises_a_blendable_render_target_only_when_on_from_level_10() {
        let off = super::format_support_with(65, 0xb000, false);
        assert_eq!(off, super::format_support(65), "switch off: as before");
        assert_eq!(
            off & (RENDER_TARGET | TYPED_UNORDERED_ACCESS_VIEW | BLENDABLE),
            0
        );
        for level in [0xa000, 0xa100, 0xb000, 0xb100] {
            let on = super::format_support_with(65, level, true);
            assert_eq!(
                on & (RENDER_TARGET | TYPED_UNORDERED_ACCESS_VIEW | BLENDABLE),
                RENDER_TARGET | BLENDABLE,
                "level {level:#x}: no typed UAV (stores would take red, not alpha)"
            );
            assert_eq!(on & (MULTISAMPLE_RENDERTARGET | MULTISAMPLE_RESOLVE), 0);
        }
        for level in [0x9100, 0x9200, 0x9300] {
            assert_eq!(
                super::format_support_with(65, level, true),
                super::format_support_with(65, level, false),
                "level {level:#x}: 9.x devices render no A8"
            );
        }
        assert_eq!(
            super::format_support_with(61, 0xb000, true),
            super::format_support_at(61, 0xb000)
        );
    }

    #[test]
    fn a8_format_support2_reports_no_typed_store() {
        assert_eq!(super::format_support2(65), 0);
    }

    /// CheckMultisampleQualityLevels(A8, 1) answers 1 wherever CheckFormatSupport advertises A8
    /// as a render target (Windows' answer; ANGLE's sample counts), and A8 MSAA stays refused.
    #[test]
    fn a8_renders_one_sample_where_it_is_a_render_target() {
        for level in [0xa000, 0xb000, 0xb100] {
            assert_eq!(super::msaa_quality_levels_with(65, 1, level, true), 1);
            for count in [2, 4, 8] {
                assert_eq!(super::msaa_quality_levels_with(65, count, level, true), 0);
            }
            assert_eq!(
                super::msaa_quality_levels_with(65, 1, level, false),
                0,
                "off"
            );
        }
        assert_eq!(
            super::msaa_quality_levels_with(65, 1, 0x9300, true),
            0,
            "9.x"
        );
        for f in [28, 45, 61, 87] {
            for count in [1, 2, 4, 8] {
                assert_eq!(
                    super::msaa_quality_levels_with(f, count, 0xb000, true),
                    msaa_quality_levels(f, count),
                    "format {f}"
                );
            }
        }
    }

    #[test]
    fn a8_stored_as_r8_clears_with_its_alpha() {
        assert_eq!(super::stored_format(65, false), 65, "switch off: as before");
        assert_eq!(super::stored_format(65, true), 61);
        assert_eq!(super::stored_format(61, true), 61);
        assert_eq!(super::stored_format(28, true), 28);
        assert_eq!(super::a8_clear([0.1f32, 0.2, 0.3, 0.75]), [0.75; 4]);
        assert_eq!(super::a8_clear([1u32, 2, 3, 4]), [4; 4]);
    }

    /// The test-only ablation (`VMMATE_D3D_A8_ABLATE`): on only with `1`; an ablated A8 view
    /// reads 1 for every alpha selector and keeps the others (D3D12 component mappings too).
    #[test]
    fn a8_ablation_is_off_unless_1_and_reads_alpha_as_one() {
        use vmmate_gpucmd::cmd::swizzle::{ALPHA, BLUE, GREEN, IDENTITY, ONE, RED, ZERO};
        assert!(super::ablate_switch(Some("1")));
        for v in [None, Some("0"), Some(""), Some("on"), Some("2")] {
            assert!(!super::ablate_switch(v), "{v:?}");
        }
        assert_eq!(super::a8_ablated_swizzle(IDENTITY), [RED, GREEN, BLUE, ONE]);
        assert_eq!(
            super::a8_ablated_swizzle([ALPHA, ALPHA, ONE, ZERO]),
            [ONE, ONE, ONE, ZERO]
        );
    }

    /// The flip: unset is on, `=0` is the kill switch, and any other value
    /// (one the controller's digit forward would drop, or another digit) leaves the default.
    #[test]
    fn a8_switch_unset_is_on_zero_kills_other_values_ignored() {
        const { assert!(super::A8_R8_DEFAULT) };
        assert!(super::a8_switch(None));
        assert!(super::a8_switch(Some("1")));
        assert!(!super::a8_switch(Some("0")));
        for v in ["", "off", "ON", "00", "2"] {
            assert_eq!(
                super::a8_switch(Some(v)),
                super::A8_R8_DEFAULT,
                "{v:?} is ignored"
            );
        }
    }
}

#[cfg(test)]
mod fill_tests {
    #[test]
    fn fill_repeating_matches_a_per_texel_fill() {
        for len in [0usize, 3, 4, 7, 8, 64, 1000, 4096 * 4 + 4] {
            for texel in [&[1u8, 2, 3, 4][..], &[9u8, 8][..], &[5u8; 16][..]] {
                let mut fast = vec![0xEEu8; len];
                super::fill_repeating(&mut fast, texel);
                let mut slow = vec![0xEEu8; len];
                for px in slow.chunks_exact_mut(texel.len()) {
                    px.copy_from_slice(texel);
                }
                assert_eq!(fast, slow, "len {len} texel {texel:?}");
            }
        }
    }
}

#[cfg(test)]
mod footprint_tests {
    use super::{tight_footprint, update_box_dims, update_box_footprint, update_buffer_range};

    const RGBA8: u32 = 28;
    const BC1: u32 = 71;
    const BC3: u32 = 77;
    const BC7: u32 = 98;

    #[test]
    fn tight_footprint_bc_non_multiple_of_4_and_1x1_mips() {
        // BC1 (8 B / 4x4 block): 5x5 -> 2x2 blocks; tight row = 16 B.
        assert_eq!(tight_footprint(BC1, 5, 5, 1, 0, 0), 32);
        // Padded row pitch (64 B > 16 B): last row is tight (16 B), not 64 B.
        assert_eq!(tight_footprint(BC1, 5, 5, 1, 64, 0), 64 + 16);
        // 1x1, 2x2, 3x3 BC1 mips with large row_pitch and depth_pitch: 1 row, 1 slice -> 8 B.
        for (w, h) in [(1, 1), (2, 2), (3, 3), (4, 4), (1, 4), (4, 1)] {
            assert_eq!(tight_footprint(BC1, w, h, 1, 256, 4096), 8, "BC1 {w}x{h}");
        }

        // BC3 (16 B / 4x4 block): 7x6 -> 2x2 blocks; tight row = 32 B.
        assert_eq!(tight_footprint(BC3, 7, 6, 1, 0, 0), 64);
        assert_eq!(tight_footprint(BC3, 7, 6, 1, 256, 0), 256 + 32);
        assert_eq!(tight_footprint(BC3, 1, 1, 1, 512, 8192), 16);
        // 5x1 -> 2x1 blocks (single block row: row_pitch unused).
        assert_eq!(tight_footprint(BC3, 5, 1, 1, 512, 0), 32);
        // 1x5 -> 1x2 blocks (two block rows: row_pitch applied once, last row tight 16 B).
        assert_eq!(tight_footprint(BC3, 1, 5, 1, 512, 0), 512 + 16);

        // BC7 (16 B / 4x4 block): 13x9 -> 4x3 blocks; tight row = 64 B.
        assert_eq!(tight_footprint(BC7, 13, 9, 1, 0, 0), 192);
        assert_eq!(tight_footprint(BC7, 13, 9, 1, 128, 0), 2 * 128 + 64);
        assert_eq!(tight_footprint(BC7, 1, 1, 1, 256, 2048), 16);
        assert_eq!(tight_footprint(BC7, 3, 2, 1, 256, 2048), 16);
    }

    #[test]
    fn tight_footprint_3d_and_padded_pitches() {
        // RGBA8 5x3x4: tight row = 20 B, rows = 3, slices = 4.
        // Padded row_pitch = 32 B, padded depth_pitch = 128 B (> 3 * 32 = 96 B).
        // Last slice is tight: 3 * 128 + 2 * 32 + 20 = 468 (not 4 * 128 = 512).
        assert_eq!(
            tight_footprint(RGBA8, 5, 3, 4, 32, 128),
            3 * 128 + 2 * 32 + 20
        );
        // Default pitches (0, 0): tight packed 20 * 3 * 4 = 240.
        assert_eq!(tight_footprint(RGBA8, 5, 3, 4, 0, 0), 240);
        // Padded row_pitch = 32, depth_pitch = 0 -> slice stride = 32 * 3 = 96;
        // last slice is still tight: 3 * 96 + 2 * 32 + 20 = 372.
        assert_eq!(tight_footprint(RGBA8, 5, 3, 4, 32, 0), 3 * 96 + 2 * 32 + 20);
        // 1x1x1 3D mip ignores huge pitches.
        assert_eq!(tight_footprint(RGBA8, 1, 1, 1, 1024, 65536), 4);
        // BC7 5x5x3: 2x2 blocks per slice (row_bytes = 32), row_pitch = 64, depth_pitch = 256.
        assert_eq!(tight_footprint(BC7, 5, 5, 3, 64, 256), 2 * 256 + 64 + 32);
        // Any zero dimension -> 0 bytes.
        assert_eq!(tight_footprint(RGBA8, 0, 4, 1, 16, 64), 0);
        assert_eq!(tight_footprint(RGBA8, 4, 0, 1, 16, 64), 0);
        assert_eq!(tight_footprint(RGBA8, 4, 4, 0, 16, 64), 0);
        assert_eq!(tight_footprint(BC7, 0, 4, 1, 64, 256), 0);
    }

    /// Regression tests for the real over-read / under-copy bugs:
    /// empty X/Y/Z boxes on textures and buffers, out-of-bounds boxes, non-3D `back > 1`, and
    /// `row_pitch == 0` / `depth_pitch == 0` on deferred UpdateSubresource.
    #[test]
    fn update_box_and_buffer_reject_empty_oob_and_handle_zero_pitches() {
        // Empty X box (left == right): previously row_pitch(_, 0) returned block_bytes > 0!
        assert_eq!(
            update_box_footprint(BC7, [16, 16, 1], false, Some([4, 0, 0, 4, 8, 1]), 64, 0),
            0
        );
        // Empty Y box (top == bottom): previously row_count(_, 0) returned 1!
        assert_eq!(
            update_box_footprint(
                RGBA8,
                [256, 64, 1],
                false,
                Some([0, 4, 0, 256, 4, 1]),
                1024,
                0
            ),
            0
        );
        // Empty Z box on 2D texture (front == back): previously com.rs hardcoded slices = 1!
        assert_eq!(
            update_box_footprint(RGBA8, [16, 16, 1], false, Some([0, 0, 0, 16, 16, 0]), 64, 0),
            0
        );
        // 2D texture with box.back > 1 and non-zero depth_pitch: out of bounds for 2D
        // (extent.back == 1), so UpdateSubresource drops the call and reads 0 bytes.
        assert_eq!(
            update_box_footprint(
                RGBA8,
                [16, 16, 1],
                false,
                Some([0, 0, 0, 8, 4, 3]),
                64,
                4096
            ),
            0
        );
        // Out-of-bounds box rejected (previously deferred.rs::update_len did not check box_within).
        assert_eq!(
            update_box_footprint(RGBA8, [8, 4, 1], false, Some([0, 0, 0, 9, 4, 1]), 64, 0),
            0
        );
        // Small BC mip (2x2) accepts block-aligned box [0,0,0..4,4,1].
        assert_eq!(
            update_box_dims([2, 2, 1], 4, false, Some([0, 0, 0, 4, 4, 1])),
            Some([4, 4, 1])
        );
        assert_eq!(
            update_box_footprint(BC7, [2, 2, 1], false, Some([0, 0, 0, 4, 4, 1]), 256, 0),
            16
        );
        // Zero row/depth pitch on 2D/3D substitutes tight pitch so deferred record matches replay
        // (previously deferred.rs::update_len multiplied by 0 and under-allocated Box<[u8]>).
        assert_eq!(
            update_box_footprint(RGBA8, [16, 8, 1], false, None, 0, 0),
            16 * 4 * 8
        );
        assert_eq!(
            update_box_footprint(RGBA8, [8, 4, 3], true, None, 64, 0),
            2 * (64 * 4) + 3 * 64 + 32
        );
        // Buffer box: rejects empty Y/Z (previously ignored), clamps right to byte_width.
        assert_eq!(update_buffer_range(256, Some([0, 0, 0, 128, 0, 1])), None);
        assert_eq!(update_buffer_range(256, Some([0, 0, 1, 128, 1, 1])), None);
        assert_eq!(update_buffer_range(256, Some([64, 0, 0, 64, 1, 1])), None);
        assert_eq!(
            update_buffer_range(256, Some([64, 0, 0, 512, 1, 1])),
            Some((64, 256))
        );
    }

    /// Places a tight source buffer right against an inaccessible PROT_NONE guard page and feeds
    /// it through `Recorder::update_volume` (inline and heap-staged) and `create_texture2d`/
    /// `create_texture3d`: any single byte read past `tight_footprint` faults with SIGSEGV/SIGBUS.
    #[cfg(unix)]
    #[test]
    fn guard_page_tight_footprint_uploads_never_over_read() {
        use crate::recorder::{Recorder, Upload, Volume};
        use std::ffi::c_void;
        use vmmate_gpucmd::cmd::{Box3, Texture2DDesc, Texture3DDesc};

        const PROT_NONE: i32 = 0x0;
        const PROT_READ: i32 = 0x1;
        const PROT_WRITE: i32 = 0x2;
        const MAP_PRIVATE: i32 = 0x02;
        #[cfg(target_os = "macos")]
        const MAP_ANON: i32 = 0x1000;
        #[cfg(not(target_os = "macos"))]
        const MAP_ANON: i32 = 0x20;
        #[cfg(target_os = "macos")]
        const SC_PAGESIZE: i32 = 29;
        #[cfg(not(target_os = "macos"))]
        const SC_PAGESIZE: i32 = 30;

        unsafe extern "C" {
            fn sysconf(name: i32) -> isize;
            fn mmap(
                addr: *mut c_void,
                len: usize,
                prot: i32,
                flags: i32,
                fd: i32,
                offset: isize,
            ) -> *mut c_void;
            fn mprotect(addr: *mut c_void, len: usize, prot: i32) -> i32;
            fn munmap(addr: *mut c_void, len: usize) -> i32;
        }

        struct Guarded {
            base: *mut u8,
            total: usize,
            start: *mut u8,
            len: usize,
        }
        impl Guarded {
            fn new(len: usize, fill: u8) -> Self {
                // SAFETY: standard POSIX sysconf/mmap/mprotect with a valid trailing guard page.
                unsafe {
                    let page = sysconf(SC_PAGESIZE).max(4096) as usize;
                    let rw = len.max(1).next_multiple_of(page);
                    let total = rw + page;
                    let base = mmap(
                        std::ptr::null_mut(),
                        total,
                        PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANON,
                        -1,
                        0,
                    );
                    assert_ne!(base, usize::MAX as *mut c_void, "mmap failed");
                    let guard = base.cast::<u8>().add(rw);
                    assert_eq!(
                        mprotect(guard.cast(), page, PROT_NONE),
                        0,
                        "mprotect failed"
                    );
                    let start = guard.sub(len);
                    std::ptr::write_bytes(start, fill, len);
                    Guarded {
                        base: base.cast(),
                        total,
                        start,
                        len,
                    }
                }
            }
            fn as_slice(&self) -> &[u8] {
                // SAFETY: `self.start..self.start + self.len` is inside the RW pages before the
                // PROT_NONE guard page.
                unsafe { std::slice::from_raw_parts(self.start, self.len) }
            }
        }
        impl Drop for Guarded {
            fn drop(&mut self) {
                // SAFETY: unmaps the exact region created by `mmap` in `Guarded::new`.
                unsafe {
                    let _ = munmap(self.base.cast(), self.total);
                }
            }
        }

        let mut rec = Recorder::new_host().expect("recorder");

        // 1) BC1, BC3, BC7 non-multiple-of-4 + 1x1 mips + padded row_pitch (> INLINE_MAX & <= INLINE_MAX)
        let cases: &[(u32, u32, u32, u32, usize, usize)] = &[
            (BC1, 5, 5, 1, 256, 0),
            (BC1, 1, 1, 1, 512, 0),
            (BC3, 7, 6, 1, 256, 0),
            (BC7, 13, 9, 1, 128, 0),
            (BC7, 1, 1, 1, 4096, 0),
            // Large enough to take the upload-heap copy path (> INLINE_MAX = 4096) with padded pitch.
            (BC7, 133, 69, 1, 1024, 0),
            // 3D uncompressed & BC7 with padded row_pitch and depth_pitch.
            (RGBA8, 17, 13, 5, 128, 2048),
            (BC7, 13, 9, 3, 256, 1024),
            (RGBA8, 1, 1, 1, 512, 4096),
        ];
        for &(fmt, w, h, d, rp, dp) in cases {
            let need = tight_footprint(fmt, w, h, d, rp, dp);
            let buf = Guarded::new(need, 0x5a);
            let (bpe, blk) = super::format_info(fmt);
            let row_bytes = w.div_ceil(blk) as usize * bpe as usize;
            let rows = h.div_ceil(blk) as usize;
            let pitch = if rp == 0 { row_bytes } else { rp };
            let slice_pitch = if dp == 0 { pitch * rows } else { dp };
            let vol = Volume {
                slice: Upload {
                    src: buf.as_slice(),
                    src_pitch: pitch,
                    row_bytes,
                    rows,
                    block: blk,
                },
                slices: d as usize,
                depth_pitch: slice_pitch,
            };
            let ext = Box3 {
                right: w,
                bottom: h,
                back: d,
                ..Default::default()
            };
            if d == 1 {
                let id = rec.create_texture2d(
                    Texture2DDesc {
                        width: w,
                        height: h,
                        mip_levels: 1,
                        array_size: 1,
                        format: fmt,
                        sample_count: 1,
                        sample_quality: 0,
                        usage: 0,
                        bind_flags: 0x8,
                        cpu_access: 0,
                        misc_flags: 0,
                    },
                    &[(vol.slice, ext)],
                );
                rec.update_volume(id, 0, None, ext, &vol);
            } else {
                let id = rec.create_texture3d(
                    Texture3DDesc {
                        width: w,
                        height: h,
                        depth: d,
                        mip_levels: 1,
                        format: fmt,
                        usage: 0,
                        bind_flags: 0x8,
                        cpu_access: 0,
                        misc_flags: 0,
                    },
                    &[(vol, ext)],
                );
                rec.update_volume(id, 0, None, ext, &vol);
            }
        }

        // 2) Empty box placed literally AT the PROT_NONE guard page (0 readable bytes):
        // update_box_footprint must return 0 so no read touches the guard page.
        let zero = Guarded::new(0, 0);
        let empty_len =
            update_box_footprint(BC7, [64, 64, 1], false, Some([0, 4, 0, 64, 4, 1]), 256, 0);
        assert_eq!(empty_len, 0);
        // SAFETY: `empty_len == 0` never dereferences `zero.start` (which points at PROT_NONE).
        let empty = unsafe { std::slice::from_raw_parts(zero.start, empty_len) };
        assert!(empty.is_empty());
    }
}
