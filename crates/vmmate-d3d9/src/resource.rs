//! Direct3D 9 resource rules. Sources: docs/specs/d3d9-tables.md section L and
//! docs/specs/d3d9-tables-o.md section O.

use crate::format::{self, Format, d3dfmt};

pub const D3D_OK: i32 = 0;
pub const D3DERR_INVALIDCALL: i32 = 0x8876_086c_u32 as i32;
pub const D3DERR_NOTAVAILABLE: i32 = 0x8876_086a_u32 as i32;
/// `CheckDeviceFormatConversion` with a device type that is no member (d3d9-tables-o.md OS-5).
pub const D3DERR_INVALIDDEVICE: i32 = 0x8876_086b_u32 as i32;
/// `CheckDeviceFormat` with `D3DUSAGE_AUTOGENMIPMAP`: the format is supported, but its
/// mipmaps are not generated (a success code).
pub const D3DOK_NOAUTOGEN: i32 = 0x0876_086f;

/// D3DPOOL values.
pub mod pool {
    pub const DEFAULT: u32 = 0;
    pub const MANAGED: u32 = 1;
    pub const SYSTEMMEM: u32 = 2;
    pub const SCRATCH: u32 = 3;
}

/// D3DUSAGE bits.
pub mod usage {
    pub const RENDERTARGET: u32 = 0x1;
    pub const DEPTHSTENCIL: u32 = 0x2;
    pub const WRITEONLY: u32 = 0x8;
    pub const SOFTWAREPROCESSING: u32 = 0x10;
    pub const DYNAMIC: u32 = 0x200;
    pub const AUTOGENMIPMAP: u32 = 0x400;
    pub const DMAP: u32 = 0x4000;
    /// D3DUSAGE_QUERY_* bits (CheckDeviceFormat only).
    pub const QUERY_LEGACYBUMPMAP: u32 = 0x8000;
    pub const QUERY_SRGBREAD: u32 = 0x1_0000;
    pub const QUERY_FILTER: u32 = 0x2_0000;
    pub const QUERY_SRGBWRITE: u32 = 0x4_0000;
    pub const QUERY_POSTPIXELSHADER_BLENDING: u32 = 0x8_0000;
    pub const QUERY_VERTEXTEXTURE: u32 = 0x10_0000;
    pub const QUERY_WRAPANDMIP: u32 = 0x20_0000;
    /// The union of the D3DUSAGE values Microsoft's headers define, as Microsoft's metadata
    /// lists them (the windows crate's `Win32::Graphics::Direct3D9` D3DUSAGE_* constants):
    /// 0x1, 0x2, 0x8, 0x10, 0x20, 0x40, 0x80, 0x100, 0x200, 0x400, 0x800, 0x1000, 0x2000,
    /// 0x4000, 0x8000, 0x10000, 0x20000, 0x40000, 0x80000, 0x100000, 0x200000, 0x800000 and
    /// 0x10000000. `CheckDeviceFormat` refuses every other bit on every resource type
    /// (d3d9-tables-o.md OF-2a, OF-2b (5a)).
    pub const DEFINED: u32 = 0x10BF_FFFB;
}

/// D3DRESOURCETYPE values.
pub mod rtype {
    pub const SURFACE: u32 = 1;
    pub const VOLUME: u32 = 2;
    pub const TEXTURE: u32 = 3;
    pub const VOLUMETEXTURE: u32 = 4;
    pub const CUBETEXTURE: u32 = 5;
    pub const VERTEXBUFFER: u32 = 6;
    pub const INDEXBUFFER: u32 = 7;
}

/// D3DDEVTYPE values.
pub mod devtype {
    pub const HAL: u32 = 1;
    pub const SW: u32 = 3;
}

/// What `CheckDeviceFormat` answers for a supported format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Support {
    /// D3D_OK.
    Yes,
    /// D3DOK_NOAUTOGEN: asked with D3DUSAGE_AUTOGENMIPMAP, supported without it.
    NoAutogen,
}

/// The executor's sRGB twin of a host (DXGI) format exists.
fn has_srgb(host: u32) -> bool {
    matches!(host, 87 | 88 | 28 | 71 | 74 | 77)
}

/// `IDirect3D9::CheckDeviceFormat` (adapter format ignored: every display format is the
/// same BGRA8 surface here). Err is D3DERR_NOTAVAILABLE, or D3DERR_INVALIDCALL for the
/// resource types of d3d9-tables-o.md OF-1a and the requests of OF-2b.
pub fn check_device_format(usage_: u32, rtype_: u32, f: u32) -> Result<Support, i32> {
    check_device_format_ext(usage_, rtype_, f, crate::format::Ext::default())
}

/// [`check_device_format`], with `msaa` (`VMMATE_D3D9_MSAA`, block M9): the depth textures
/// of [`format::depth_texture`] (INTZ, DF24, DF16) as `D3DUSAGE_DEPTHSTENCIL` textures
/// (d3d9-tables-o.md OF-5), and RESZ (d3d9-tables.md MS-12, d3d9-tables-o.md OF-5).
pub fn check_device_format_ext(
    usage_: u32,
    rtype_: u32,
    f: u32,
    ext: format::Ext,
) -> Result<Support, i32> {
    use usage as u;
    const NA: i32 = D3DERR_NOTAVAILABLE;
    // d3d9-tables-o.md OF-1a: resource types 1 to 5 only
    if !(rtype::SURFACE..=rtype::CUBETEXTURE).contains(&rtype_) {
        return Err(D3DERR_INVALIDCALL);
    }
    // d3d9-tables-o.md OF-2b: refused before the format is looked at
    if runtime_refuses(usage_, rtype_, f) {
        return Err(D3DERR_INVALIDCALL);
    }
    // d3d9-tables.md MS-12, d3d9-tables-o.md OF-5: with VMMATE_D3D9_MSAA the RESZ FOURCC is
    // offered exactly for D3DUSAGE_RENDERTARGET alone on D3DRTYPE_SURFACE; nothing below
    // applies to it (OF-2 (1)). Without the switch it is in no row of table O-1.
    if ext.msaa && f == d3dfmt::RESZ {
        return if usage_ == u::RENDERTARGET && rtype_ == rtype::SURFACE {
            Ok(Support::Yes)
        } else {
            Err(NA)
        };
    }
    // depth textures are textures with the depth-stencil usage, nothing else (no
    // surfaces, cube maps, mips generation or sRGB)
    if ext.msaa
        && format::depth_texture(f).is_some()
        && (rtype_ != rtype::TEXTURE || usage_ != u::DEPTHSTENCIL)
    {
        return Err(NA);
    }
    if f == d3dfmt::NULL {
        // render target only (no memory to sample)
        // d3d9-tables-o.md OF-4: RENDERTARGET and nothing but it and
        // QUERY_POSTPIXELSHADER_BLENDING (the undefined bits are OF-2b (5a)'s)
        return if usage_ & u::RENDERTARGET != 0
            && usage_ & !(u::RENDERTARGET | u::QUERY_POSTPIXELSHADER_BLENDING) == 0
        {
            Ok(Support::Yes)
        } else {
            Err(NA)
        };
    }
    let info = format::info_ext(f, ext).ok_or(NA)?;
    if info.cpu_only {
        return Err(NA);
    }
    // d3d9-tables-o.md OF-6: D3DUSAGE_QUERY_VERTEXTEXTURE is never available without
    // `compat` (VMMATE_D3D9_COMPAT). With it, the bit is available for every offered format
    // of classes a to i and the rows of OF-7 and OF-8 (the checks below still decide the
    // request's other bits), and never for a depth class.
    if usage_ & u::QUERY_VERTEXTEXTURE != 0 && (!ext.compat || info.depth) {
        return Err(NA);
    }
    let volume = matches!(rtype_, rtype::VOLUME | rtype::VOLUMETEXTURE);
    if volume && matches!(f, d3dfmt::ATI1 | d3dfmt::ATI2) {
        return Err(NA);
    }
    // sRGB reads/writes through views of the format's sRGB twin
    if usage_ & (u::QUERY_SRGBREAD | u::QUERY_SRGBWRITE) != 0 && !has_srgb(info.host) {
        return Err(NA);
    }
    if usage_ & u::RENDERTARGET != 0 && (volume || !(info.render_target || format::is_display(f))) {
        return Err(NA);
    }
    if usage_ & u::DEPTHSTENCIL != 0 && (volume || !info.depth) {
        return Err(NA);
    }
    // the lockable depth formats are depth surfaces only, not depth textures (D3D9
    // drivers do not offer D16_LOCKABLE / D32F_LOCKABLE shadow maps)
    if matches!(f, d3dfmt::D16_LOCKABLE | d3dfmt::D32F_LOCKABLE) && rtype_ != rtype::SURFACE {
        return Err(NA);
    }
    // depth formats as textures: not sampled yet (INTZ etc. phase 2)
    if info.depth && usage_ & u::DEPTHSTENCIL == 0 && rtype_ != rtype::SURFACE {
        return Err(NA);
    }
    // mips generated on the GPU: filterable, renderable colour formats only; others are
    // supported without autogeneration (D3DOK_NOAUTOGEN, a success code)
    if usage_ & u::AUTOGENMIPMAP != 0 {
        // dynamic textures are rewritten by the CPU: no generated chain
        if volume || usage_ & u::DYNAMIC != 0 {
            return Err(NA);
        }
        // (the executor generates mips by rendering: no depth, block-compressed, CPU-
        // converted or 32-bit float formats)
        let float32 = matches!(f, d3dfmt::R32F | d3dfmt::G32R32F | d3dfmt::A32B32G32R32F);
        if info.depth || info.is_compressed() || info.conv != format::Conv::None || float32 {
            return Ok(Support::NoAutogen);
        }
    }
    Ok(Support::Yes)
}

/// The requests `CheckDeviceFormat` refuses with D3DERR_INVALIDCALL whatever the format
/// (d3d9-tables-o.md OF-2b): (1) DEPTHSTENCIL with AUTOGENMIPMAP; (2) on a volume type
/// RENDERTARGET, DEPTHSTENCIL or AUTOGENMIPMAP; (2a) on VOLUME also QUERY_VERTEXTEXTURE
/// without RENDERTARGET; (3), (3a) on SURFACE without RENDERTARGET the autogeneration,
/// dynamic, query, DMAP and SOFTWAREPROCESSING bits they name; (3b) on SURFACE RENDERTARGET
/// with QUERY_VERTEXTEXTURE; (4) DEPTHSTENCIL with one of the 48 D3DFORMAT members of
/// [`colour_member`]; (5) AUTOGENMIPMAP with MULTI2_ARGB8 on a texture or cube texture; (5a)
/// every bit outside [`usage::DEFINED`] on every type; (5b) DMAP on every type but TEXTURE;
/// (5c) BINARYBUFFER with every usage on every type but SURFACE, and on SURFACE with every
/// usage but 0; (5d) UNKNOWN with every usage on every type. The other members that are
/// neither depth nor stencil formats (OF-2b (4a): VERTEXDATA, INDEX16, INDEX32,
/// A2B10G10R10_XR_BIAS) get the answer of a value that is no format.
fn runtime_refuses(usage_: u32, rtype_: u32, f: u32) -> bool {
    use usage as u;
    const SURFACE_BITS: u32 = u::AUTOGENMIPMAP
        | u::DYNAMIC
        | u::QUERY_SRGBREAD
        | u::QUERY_SRGBWRITE
        | u::QUERY_VERTEXTEXTURE
        | u::QUERY_FILTER
        | u::QUERY_POSTPIXELSHADER_BLENDING
        | u::DMAP
        | u::SOFTWAREPROCESSING
        | u::QUERY_LEGACYBUMPMAP
        | u::QUERY_WRAPANDMIP;
    let ds_ag = u::DEPTHSTENCIL | u::AUTOGENMIPMAP;
    let no_rt = usage_ & u::RENDERTARGET == 0;
    usage_ & ds_ag == ds_ag
        || (matches!(rtype_, rtype::VOLUME | rtype::VOLUMETEXTURE)
            && usage_ & (u::RENDERTARGET | u::DEPTHSTENCIL | u::AUTOGENMIPMAP) != 0)
        || (rtype_ == rtype::VOLUME && no_rt && usage_ & u::QUERY_VERTEXTEXTURE != 0)
        || (rtype_ == rtype::SURFACE && no_rt && usage_ & SURFACE_BITS != 0)
        || (rtype_ == rtype::SURFACE && !no_rt && usage_ & u::QUERY_VERTEXTEXTURE != 0)
        || (usage_ & u::DEPTHSTENCIL != 0 && colour_member(f))
        || (f == d3dfmt::MULTI2_ARGB8
            && matches!(rtype_, rtype::TEXTURE | rtype::CUBETEXTURE)
            && usage_ & u::AUTOGENMIPMAP != 0)
        || usage_ & !u::DEFINED != 0
        || (rtype_ != rtype::TEXTURE && usage_ & u::DMAP != 0)
        || (f == d3dfmt::BINARYBUFFER && (rtype_ != rtype::SURFACE || usage_ != 0))
        || f == d3dfmt::UNKNOWN
}

/// The 48 D3DFORMAT members that step F2 asks and that are neither depth nor stencil formats
/// (d3d9-tables-o.md OF-2b (4)): the 38 of table O-1's rows a to i and l (YUY2, UYVY), and
/// the ten of OC-4a's twelve that are not depth or stencil formats.
fn colour_member(f: u32) -> bool {
    use d3dfmt as d;
    (d::R8G8B8..=d::A16B16G16R16).contains(&f)
        || matches!(
            f,
            d::A8P8
                | d::P8
                | d::L8
                | d::A8L8
                | d::A4L4
                | d::V8U8
                | d::L6V5U5
                | d::X8L8V8U8
                | d::Q8W8V8U8
                | d::V16U16
                | d::A2W10V10U10
                | d::UYVY
                | d::R8G8_B8G8
                | d::YUY2
                | d::G8R8_G8B8
                | d::DXT1
                | d::DXT2
                | d::DXT3
                | d::DXT4
                | d::DXT5
                | d::L16
                | d::Q16W16V16U16
                | d::MULTI2_ARGB8
                | d::R16F
                | d::G16R16F
                | d::A16B16G16R16F
                | d::R32F
                | d::G32R32F
                | d::A32B32G32R32F
                | d::CXV8U8
                | d::A1
        )
}

/// What a `Create*` call makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Texture,
    Cube,
    Volume,
    /// CreateRenderTarget(Ex).
    RenderTarget,
    /// CreateDepthStencilSurface(Ex).
    DepthStencil,
    /// CreateOffscreenPlainSurface(Ex).
    Offscreen,
}

impl Kind {
    fn is_texture(self) -> bool {
        matches!(self, Kind::Texture | Kind::Cube | Kind::Volume)
    }

    /// The resource type `CheckDeviceFormat` is asked for.
    fn rtype(self) -> u32 {
        match self {
            Kind::Texture => rtype::TEXTURE,
            Kind::Cube => rtype::CUBETEXTURE,
            Kind::Volume => rtype::VOLUMETEXTURE,
            _ => rtype::SURFACE,
        }
    }
}

/// A `Create*` request.
#[derive(Clone, Copy, Debug)]
pub struct CreateDesc {
    pub kind: Kind,
    pub format: u32,
    pub pool: u32,
    pub usage: u32,
    pub width: u32,
    pub height: u32,
    /// 1 except for volumes.
    pub depth: u32,
    /// Requested levels (0 = full chain); 1 for surfaces.
    pub levels: u32,
    /// The device is a D3D9Ex device.
    pub ex: bool,
}

/// Validates a texture or surface creation. Err is the HRESULT the call returns
/// (D3DERR_INVALIDCALL: D3D9 answers unsupported formats this way too).
pub fn check_create(d: &CreateDesc) -> Result<(), i32> {
    check_create_ext(d, crate::format::Ext::default())
}

/// [`check_create`] with `msaa` (`VMMATE_D3D9_MSAA`): the formats
/// [`check_device_format_ext`] adds (depth textures in D3DPOOL_DEFAULT).
pub fn check_create_ext(d: &CreateDesc, ext: format::Ext) -> Result<(), i32> {
    use usage as u;
    const INV: i32 = D3DERR_INVALIDCALL;
    if d.pool > pool::SCRATCH {
        return Err(INV);
    }
    // managed offscreen plain surfaces do not exist; D3D9Ex has no managed pool
    if d.pool == pool::MANAGED && (d.kind == Kind::Offscreen || d.ex) {
        return Err(INV);
    }
    if d.kind.is_texture() {
        if d.usage & u::WRITEONLY != 0 {
            return Err(INV);
        }
        // d3d9-tables-o.md OC-3: also refused in the scratch pool
        if d.usage & u::AUTOGENMIPMAP != 0
            && (d.kind == Kind::Volume
                || matches!(d.pool, pool::SYSTEMMEM | pool::SCRATCH)
                || d.levels > 1)
        {
            return Err(INV);
        }
        if d.kind == Kind::Volume && d.usage & (u::RENDERTARGET | u::DEPTHSTENCIL) != 0 {
            return Err(INV);
        }
    }
    let info = format::info_ext(d.format, ext).ok_or(INV)?;
    // ATI1N and ATI2N without VMMATE_D3D9_CAPS are not offered, and then no pool takes them,
    // scratch included (docs/specs/d3d9-tables.md AT-1, AT-3; volumes AT-3a, NEEDS-SOURCE)
    if !ext.ati && matches!(d.format, d3dfmt::ATI1 | d3dfmt::ATI2) {
        return Err(INV);
    }
    if d.format == d3dfmt::NULL
        && !(d.kind == Kind::RenderTarget
            || (d.kind == Kind::Texture && d.usage & u::RENDERTARGET != 0))
    {
        return Err(INV);
    }
    if d.width == 0 || d.height == 0 || d.depth == 0 {
        return Err(INV);
    }
    if d.usage & u::DYNAMIC != 0 && matches!(d.pool, pool::MANAGED | pool::SCRATCH) {
        return Err(INV);
    }
    // render targets and depth buffers: GPU-only memory, never dynamic
    let bind = match d.kind {
        Kind::RenderTarget => u::RENDERTARGET,
        Kind::DepthStencil => u::DEPTHSTENCIL,
        _ => d.usage & (u::RENDERTARGET | u::DEPTHSTENCIL),
    };
    if bind != 0 && (d.pool != pool::DEFAULT || d.usage & u::DYNAMIC != 0) {
        return Err(INV);
    }
    // d3d9-tables-o.md OC-4c: INTZ, DF24 and DF16 (offered with VMMATE_D3D9_MSAA) are created
    // in exactly one request, CreateTexture with D3DUSAGE_DEPTHSTENCIL alone in the default
    // pool; every other usage, pool and kind is refused.
    if matches!(d.format, d3dfmt::INTZ | d3dfmt::DF24 | d3dfmt::DF16)
        && !(d.kind == Kind::Texture && d.pool == pool::DEFAULT && d.usage == u::DEPTHSTENCIL)
    {
        return Err(INV);
    }
    if d.pool == pool::SCRATCH {
        // Scratch resources take every format the runtime knows, whatever the device
        // supports (OC-4), the D3DFORMAT members outside table O-1 included (OC-4a), except
        // the depth formats of table O-1's row j, which the scratch pool refuses in every
        // kind (OC-4d, Windows run 10); the lockable depth formats of row k are created there.
        if info.depth && !matches!(d.format, d3dfmt::D16_LOCKABLE | d3dfmt::D32F_LOCKABLE) {
            return Err(INV);
        }
        // OC-4a (Windows run 17): BINARYBUFFER is a scratch texture, cube texture or volume
        // texture, never an offscreen plain surface
        if d.format == d3dfmt::BINARYBUFFER && !d.kind.is_texture() {
            return Err(INV);
        }
    } else if check_device_format_ext(bind, d.kind.rtype(), d.format, ext).is_err() {
        // OC-4: the other pools need the device's support for the resource type, for the
        // request's bind usage alone. OC-6, the system-memory exception for depth formats,
        // is withdrawn (Windows run 10): system memory refuses them as OC-4 says.
        return Err(INV);
    }
    // DXTn resources are whole blocks (YUY2/UYVY are not checked)
    if info.verify_size
        && (!d.width.is_multiple_of(info.block_w) || !d.height.is_multiple_of(info.block_h))
    {
        return Err(INV);
    }
    Ok(())
}

/// Validates a vertex or index buffer creation (D3DERR_INVALIDCALL on failure).
pub fn check_buffer(pool_: u32, usage_: u32, ex: bool) -> Result<(), i32> {
    if pool_ >= pool::SCRATCH || (ex && pool_ == pool::MANAGED) {
        return Err(D3DERR_INVALIDCALL);
    }
    // d3d9-tables-o.md OC-8: managed and dynamic together are refused
    if pool_ == pool::MANAGED && usage_ & usage::DYNAMIC != 0 {
        return Err(D3DERR_INVALIDCALL);
    }
    if usage_ & (usage::RENDERTARGET | usage::DEPTHSTENCIL) != 0 {
        return Err(D3DERR_INVALIDCALL);
    }
    Ok(())
}

/// What a `Create*` call with a `pSharedHandle` makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shared {
    Texture,
    Cube,
    Volume,
    Offscreen,
    Buffer,
    /// CreateRenderTarget / CreateDepthStencilSurface.
    Target,
}

/// A `Create*` call passed a non-NULL `pSharedHandle`; `handle_set`: `*pSharedHandle` is not
/// NULL (d3d9-tables-o.md OC-9). A vertex or index buffer is never created: OC-8's pool
/// refusals (and OC-2's managed pool on Direct3D 9Ex) give D3DERR_INVALIDCALL, the other pools
/// D3DERR_NOTAVAILABLE. Without Direct3D 9Ex every other kind is D3DERR_INVALIDCALL. On
/// Direct3D 9Ex a render target and a depth buffer pass, the other kinds pass in
/// D3DPOOL_DEFAULT, and a system-memory 2D texture of one level or offscreen surface passes
/// when `*pSharedHandle` points at the application's memory.
pub fn check_shared(
    t: Shared,
    pool_: u32,
    levels: u32,
    handle_set: bool,
    ex: bool,
) -> Result<(), i32> {
    if t == Shared::Buffer {
        return Err(
            if pool_ >= pool::SCRATCH || (ex && pool_ == pool::MANAGED) {
                D3DERR_INVALIDCALL
            } else {
                D3DERR_NOTAVAILABLE
            },
        );
    }
    if !ex {
        return Err(D3DERR_INVALIDCALL);
    }
    match t {
        Shared::Target => Ok(()),
        Shared::Texture | Shared::Offscreen if pool_ == pool::SYSTEMMEM => {
            if handle_set && (t == Shared::Offscreen || levels == 1) {
                Ok(())
            } else {
                Err(D3DERR_INVALIDCALL)
            }
        }
        _ if pool_ != pool::DEFAULT => Err(D3DERR_INVALIDCALL),
        _ => Ok(()),
    }
}

/// `IDirect3D9::CheckDeviceFormatConversion`: a format "converts" to itself, whatever
/// it is (d3d9-tables-o.md OS-5); otherwise to a display format from a format
/// with an executor format (StretchRect's colour conversion; the CPU-only 4:2:2 and 3Dc
/// formats are not offered). An adapter other than 0 and D3DFMT_UNKNOWN on either side are
/// invalid calls, every device type outside 1 to 4 D3DERR_INVALIDDEVICE, and D3DDEVTYPE_SW
/// answers D3DERR_NOTAVAILABLE where HAL answers D3D_OK; REF and NULLREF answer as HAL.
pub fn check_format_conversion(adapter: u32, dev_type: u32, src: u32, dst: u32) -> Result<(), i32> {
    // d3d9-tables-o.md OS-5: one adapter
    if adapter != 0 {
        return Err(D3DERR_INVALIDCALL);
    }
    // d3d9-tables-o.md OS-5 (Windows runs 17 and 20): only 1 to 4 are members of D3DDEVTYPE
    if !(1..=4).contains(&dev_type) {
        return Err(D3DERR_INVALIDDEVICE);
    }
    // d3d9-tables-o.md OS-5: UNKNOWN is an invalid call
    if src == d3dfmt::UNKNOWN || dst == d3dfmt::UNKNOWN {
        return Err(D3DERR_INVALIDCALL);
    }
    let converts = src == dst
        || matches!(format::info(src), Some(i) if !i.cpu_only && !i.depth && format::is_display(dst));
    // d3d9-tables-o.md OS-5: the software device type converts nothing
    if !converts || dev_type == devtype::SW {
        return Err(D3DERR_NOTAVAILABLE);
    }
    Ok(())
}

/// D3DSWAPEFFECT values.
pub mod swap {
    pub const DISCARD: u32 = 1;
    pub const FLIP: u32 = 2;
    pub const COPY: u32 = 3;
    pub const OVERLAY: u32 = 4;
    pub const FLIPEX: u32 = 5;
}

/// D3DPRESENT_PARAMETERS' swap chain shape for CreateDevice(Ex) / Reset(Ex): a known swap
/// effect (FLIPEX on D3D9Ex only; OVERLAY on neither, NP-1 as amended from Windows run 10),
/// at most 3 back buffers (30 on D3D9Ex), and one with D3DSWAPEFFECT_COPY (a count of 0 means 1;
/// d3d9-tables-n.md NP-1 to NP-3).
pub fn check_swap_chain(swap_effect: u32, back_buffers: u32, ex: bool) -> Result<(), i32> {
    let known = match swap_effect {
        swap::DISCARD | swap::FLIP | swap::COPY => true,
        swap::FLIPEX => ex,
        _ => false,
    };
    let n = back_buffers.max(1);
    let max = if ex { 30 } else { 3 };
    if !known || n > max || (swap_effect == swap::COPY && n > 1) {
        Err(D3DERR_INVALIDCALL)
    } else {
        Ok(())
    }
}

/// The presentation intervals the device offers (D3DCAPS9::PresentationIntervals):
/// IMMEDIATE, ONE, TWO, THREE, FOUR.
pub const PRESENT_INTERVALS: u32 = 0x8000_0000 | 1 | 2 | 4 | 8;

/// D3DPRESENT_PARAMETERS::PresentationInterval: DEFAULT (0) or one interval the device
/// offers; a windowed swap chain takes DEFAULT, ONE and IMMEDIATE only (d3d9-tables-n.md NP-4;
/// Microsoft's D3DPRESENT page and Windows run 10 for the windowed set).
pub fn check_present_interval(interval: u32, windowed: bool) -> Result<(), i32> {
    let offered = if windowed {
        0x8000_0000 | 1
    } else {
        PRESENT_INTERVALS
    };
    if interval == 0 || (interval.is_power_of_two() && offered & interval != 0) {
        Ok(())
    } else {
        Err(D3DERR_INVALIDCALL)
    }
}

/// User clip planes the device has (D3DCAPS9::MaxUserClipPlanes).
pub const MAX_CLIP_PLANES: u32 = 6;

/// The plane Set/GetClipPlane `index` names: D3D9 accepts any index and maps those past
/// the device's planes to its last one (d3d9-tables-o.md OP-2).
pub fn clip_plane_slot(index: u32) -> usize {
    index.min(MAX_CLIP_PLANES - 1) as usize
}

/// One end of a StretchRect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StretchEnd {
    /// A render target surface, back buffer or render-target texture level.
    RenderTarget,
    /// A texture level that is not a render target.
    Texture,
    /// An offscreen plain surface.
    Offscreen,
    /// A depth stencil surface.
    DepthStencil,
    /// A level of a depth-stencil texture (INTZ and the like): no StretchRect end.
    DepthTexture,
}

/// `IDirect3DDevice9::StretchRect`'s pool and surface-kind rules (D3D9; d3d9-tables-o.md
/// OS-1): both ends in D3DPOOL_DEFAULT; the destination a render target, or
/// an offscreen plain surface when the source is one and the copy does not stretch
/// (`stretching`: the two rectangles differ in size); a plain texture level only as a
/// source into a render target, when the device can stretch from textures; depth only
/// from a depth stencil surface to another, never from or to a depth texture.
pub fn check_stretch(
    src: StretchEnd,
    src_pool: u32,
    dst: StretchEnd,
    dst_pool: u32,
    from_textures: bool,
    stretching: bool,
) -> Result<(), i32> {
    use StretchEnd as E;
    let ok = src_pool == pool::DEFAULT
        && dst_pool == pool::DEFAULT
        && match (src, dst) {
            (E::DepthTexture, _) | (_, E::DepthTexture) => false,
            (E::DepthStencil, E::DepthStencil) => true,
            (E::DepthStencil, _) | (_, E::DepthStencil) => false,
            (_, E::Texture) => false,
            (E::Texture, E::RenderTarget) => from_textures,
            (E::Texture, _) => false,
            // d3d9-tables-o.md OS-1: a copy, not a stretch
            (E::Offscreen, E::Offscreen) => !stretching,
            (_, E::Offscreen) => false,
            (_, E::RenderTarget) => true,
        };
    if ok { Ok(()) } else { Err(D3DERR_INVALIDCALL) }
}

/// Formats `IDirect3DSurface9::GetDC` gives a GDI device context for (the RGB formats
/// GDI draws into: 32-bit BGRX/BGRA, 24-bit, 16-bit 565/555; d3d9-tables-o.md OL-2), outside
/// the scratch pool (OL-3a).
pub fn dc_format(f: u32, pool_: u32) -> bool {
    // d3d9-tables-o.md OL-3a: no context for a scratch surface
    pool_ != pool::SCRATCH
        && matches!(
            f,
            d3dfmt::A8R8G8B8
                | d3dfmt::X8R8G8B8
                | d3dfmt::R5G6B5
                | d3dfmt::X1R5G5B5
                | d3dfmt::A1R5G5B5
                | d3dfmt::R8G8B8
        )
}

/// `UpdateTexture`: from a D3DPOOL_SYSTEMMEM texture into a D3DPOOL_DEFAULT one (D3D9:
/// the source in system memory, not scratch; the destination GPU-only).
pub fn check_update_texture(src_pool: u32, dst_pool: u32) -> Result<(), i32> {
    if src_pool == pool::SYSTEMMEM && dst_pool == pool::DEFAULT {
        Ok(())
    } else {
        Err(D3DERR_INVALIDCALL)
    }
}

/// One surface of an `UpdateSurface` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfaceEnd {
    pub d3dfmt: u32,
    pub depth: bool,
    pub pool: u32,
    pub size: [u32; 2],
    pub block: [u32; 2],
}

/// `IDirect3DDevice9::UpdateSurface`: refuses a `D3DPOOL_DEFAULT` source, a destination outside
/// `D3DPOOL_DEFAULT`, format mismatches, depth formats, and rectangles that are empty, inverted,
/// outside their surface or off the format's block grid, returning the resolved source rectangle
/// (`None` = whole source) and destination point (`None` = `(0, 0)`). `D3DPOOL_MANAGED` and
/// `D3DPOOL_SCRATCH` sources stay accepted: the Direct3D 8 wrapper
/// (`vmmate-d3d/src/d3d9/d3d8.rs::dev_copy_rects`) calls `UpdateSurface` with them when the
/// destination is `D3DPOOL_DEFAULT`. The grid is Windows' rule for DXT1 to DXT5; for the other
/// block formats (ATI1N, ATI2N, YUY2, UYVY) it is our own choice (OWN): the copy moves whole
/// blocks, so a rectangle that splits one would write texels outside it.
pub fn check_update_surface(
    src: SurfaceEnd,
    dst: SurfaceEnd,
    src_rect: Option<[i32; 4]>,
    dst_point: Option<[i32; 2]>,
) -> Result<([i32; 4], [i32; 2]), i32> {
    if src.pool == pool::DEFAULT
        || dst.pool != pool::DEFAULT
        || src.d3dfmt != dst.d3dfmt
        || src.depth
        || dst.depth
    {
        return Err(D3DERR_INVALIDCALL);
    }
    let sr = match src_rect {
        Some(r) => r,
        None => [
            0,
            0,
            i32::try_from(src.size[0]).map_err(|_| D3DERR_INVALIDCALL)?,
            i32::try_from(src.size[1]).map_err(|_| D3DERR_INVALIDCALL)?,
        ],
    };
    let dp = dst_point.unwrap_or([0, 0]);
    let dr =
        crate::d3d8::copy_rect_dest(sr, dp, src.size, dst.size, false).ok_or(D3DERR_INVALIDCALL)?;
    let on_grid = |rect: [i32; 4], [w, h]: [u32; 2], [bw, bh]: [u32; 2]| {
        let (bw, bh) = (i64::from(bw.max(1)), i64::from(bh.max(1)));
        let [l, t, r, b] = rect.map(i64::from);
        let on = |v: i64, n: i64| v % n == 0;
        let ends = |v: i64, edge: u32, n: i64| on(v, n) || v == i64::from(edge);
        on(l, bw) && on(t, bh) && ends(r, w, bw) && ends(b, h, bh)
    };
    if !on_grid(sr, src.size, src.block) || !on_grid(dr, dst.size, dst.block) {
        return Err(D3DERR_INVALIDCALL);
    }
    Ok((sr, dp))
}

/// The `usage` of `CreateRenderTargetEx` / `CreateDepthStencilSurfaceEx` /
/// `CreateOffscreenPlainSurfaceEx`: all three refuse the bind usages (the kind's own
/// included), D3DUSAGE_DYNAMIC, D3DUSAGE_WRITEONLY and D3DUSAGE_AUTOGENMIPMAP
/// (d3d9-tables-o.md OC-7).
pub fn check_ex_surface_usage(usage_: u32) -> Result<(), i32> {
    // d3d9-tables-o.md OC-7: the same five bits for the three methods
    let bad = usage::RENDERTARGET
        | usage::DEPTHSTENCIL
        | usage::DYNAMIC
        | usage::WRITEONLY
        | usage::AUTOGENMIPMAP;
    if usage_ & bad != 0 {
        Err(D3DERR_INVALIDCALL)
    } else {
        Ok(())
    }
}

/// Whether a surface or volume may be locked at all (D3D9: CPU-visible pools, dynamic
/// textures, lockable render targets, offscreen plain surfaces, lockable depth formats).
pub fn lockable(kind: Kind, pool_: u32, usage_: u32, format: u32, lockable_rt: bool) -> bool {
    if pool_ != pool::DEFAULT || usage_ & usage::DYNAMIC != 0 {
        return true;
    }
    match kind {
        Kind::Offscreen => true,
        Kind::RenderTarget => lockable_rt,
        Kind::DepthStencil => matches!(format, d3dfmt::D16_LOCKABLE | d3dfmt::D32F_LOCKABLE),
        Kind::Texture | Kind::Cube | Kind::Volume => false,
    }
}

/// `UnlockRect` of a surface that is not locked: texture levels answer D3D_OK, a cube face
/// unlocked through `IDirect3DCubeTexture9::UnlockRect` (`via_texture`) outside
/// D3DPOOL_DEFAULT too, every other surface and volume D3DERR_INVALIDCALL
/// (d3d9-tables-o.md OL-1).
pub fn unlock_unlocked(kind: Kind, pool_: u32, via_texture: bool) -> i32 {
    let ok = match kind {
        Kind::Texture => true,
        // d3d9-tables-o.md OL-1: the cube texture's own UnlockRect, outside the default pool
        Kind::Cube => via_texture && pool_ != pool::DEFAULT,
        _ => false,
    };
    if ok { D3D_OK } else { D3DERR_INVALIDCALL }
}

/// A level being locked.
#[derive(Clone, Copy, Debug)]
pub struct LockLevel<'a> {
    pub kind: Kind,
    pub pool: u32,
    pub fmt: &'a Format,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    /// D3D9 row and slice pitch of the level (as LockRect reports them: `Format::lock_pitch`).
    pub row_pitch: u32,
    pub slice_pitch: u32,
}

/// An accepted lock: the byte offset of the box's first texel (or block) from the
/// level's start, and the region the lock covers, clamped to the level
/// (left, top, right, bottom; what the unlock uploads; None: the whole level).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Locked {
    pub offset: i64,
    pub region: Option<[u32; 4]>,
}

/// An accepted lock of `l`: the byte offset of the region's first texel (or block) from the level's start,
/// and the part of the level the unlock uploads (None: the whole level). `b` is (left, top, front, right,
/// bottom, back) as the application passed it (None: the whole level); Err = HRESULT.
///
/// docs/specs/d3d9-tables.md L.1 and AT-2. No region locks the whole level at offset 0 (LK-1). A
/// region is irregular when it is empty, inverted, has a negative edge, extends past the level or
/// lies outside it, or (block formats) starts off the block grid or ends neither on it nor at the
/// level's edge (LK-2). A surface level outside `D3DPOOL_DEFAULT` accepts an irregular rectangle,
/// and the offset depends only on its left and top: top x pitch + left x bytes per texel, or
/// floor(top / block height) x pitch + floor(left / block width) x block bytes (LK-2); a
/// [`Format::broken_pitch`] format counts per texel, one byte each (AT-2). `D3DPOOL_DEFAULT`
/// answers through [`default_pool_lock`] (LK-2a). A volume refuses an irregular box, and a box
/// whose front is not before its back or that passes the volume's depth (LK-3; the block-grid
/// part of irregularity applies to volume boxes too: LK-3a, NEEDS-SOURCE, as LK-3 is silent
/// on block formats); its offset adds front x slice pitch. The unlock uploads only the part of the
/// region inside the level, the whole level when no part is inside (LK-4).
pub fn check_lock(l: &LockLevel, b: Option<[i32; 6]>) -> Result<Locked, i32> {
    let Some(b) = b else {
        return Ok(Locked {
            offset: 0,
            region: None,
        });
    };
    let [left, top, front, right, bottom, back] = b.map(i64::from);
    let f = l.fmt;
    let (bw, bh, bytes) = if f.broken_pitch() {
        (1, 1, 1)
    } else {
        (
            i64::from(f.block_w),
            i64::from(f.block_h),
            i64::from(f.block_bytes),
        )
    };
    let (w, h) = (i64::from(l.width), i64::from(l.height));
    let irregular = left >= right
        || top >= bottom
        || left < 0
        || top < 0
        || right > w
        || bottom > h
        || left % bw != 0
        || top % bh != 0
        || (right % bw != 0 && right != w)
        || (bottom % bh != 0 && bottom != h);
    let offset = top.div_euclid(bh) * i64::from(l.row_pitch) + left.div_euclid(bw) * bytes;
    let offset = if l.kind == Kind::Volume {
        if irregular || front >= back || front < 0 || back > i64::from(l.depth) {
            return Err(D3DERR_INVALIDCALL);
        }
        offset + front * i64::from(l.slice_pitch)
    } else if l.pool == pool::DEFAULT {
        default_pool_lock(f, irregular, offset)?
    } else {
        offset
    };
    let clamped = [
        left.clamp(0, w),
        top.clamp(0, h),
        right.clamp(0, w),
        bottom.clamp(0, h),
    ];
    let region =
        (clamped[0] < clamped[2] && clamped[1] < clamped[3]).then(|| clamped.map(|v| v as u32));
    Ok(Locked { offset, region })
}

/// The answer of a surface lock in `D3DPOOL_DEFAULT` (a dynamic texture or an offscreen plain
/// surface), given whether the rectangle is irregular (LK-2) and LK-2's offset:
/// docs/specs/d3d9-tables.md LK-2a. The driver answers these locks and the only Windows record
/// is WARP's, so the rule keeps build A's answers until a GPU driver's record decides (TODAY;
/// NEEDS-SOURCE): a block format refuses an irregular rectangle with `D3DERR_INVALIDCALL`,
/// every other format accepts it as LK-2 does, and the offsets are LK-2's (WARP instead refuses
/// irregular `A8R8G8B8` rectangles too and counts `DXT1` offsets as top x pitch + left x 8;
/// table L-1). This is the one place those answers live.
fn default_pool_lock(f: &Format, irregular: bool, offset: i64) -> Result<i64, i32> {
    if irregular && f.has_blocks() && !f.broken_pitch() {
        return Err(D3DERR_INVALIDCALL);
    }
    Ok(offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::d3dfmt as f;

    const FOURCC_ATI2: u32 = u32::from_le_bytes(*b"ATI2");

    fn create(kind: Kind, format: u32, pool_: u32, usage_: u32, w: u32, h: u32) -> Result<(), i32> {
        check_create(&CreateDesc {
            kind,
            format,
            pool: pool_,
            usage: usage_,
            width: w,
            height: h,
            depth: 1,
            levels: 1,
            ex: false,
        })
    }

    fn volume(format: u32, pool_: u32, w: u32, h: u32, d: u32) -> Result<(), i32> {
        check_create(&CreateDesc {
            kind: Kind::Volume,
            format,
            pool: pool_,
            usage: 0,
            width: w,
            height: h,
            depth: d,
            levels: 1,
            ex: false,
        })
    }

    #[test]
    fn check_device_format_table() {
        use rtype::*;
        assert_eq!(
            check_device_format(0, TEXTURE, f::A8R8G8B8),
            Ok(Support::Yes)
        );
        assert_eq!(
            check_device_format(0, VOLUMETEXTURE, f::DXT1),
            Ok(Support::Yes)
        );
        // 4:2:2 and 3Dc (known to the runtime, CPU-only) and unknown fourccs: not
        // supported by the device
        for fmt in [f::YUY2, f::UYVY, FOURCC_ATI2, 0x1234_5678] {
            for t in [SURFACE, TEXTURE, CUBETEXTURE, VOLUMETEXTURE] {
                assert_eq!(check_device_format(0, t, fmt), Err(D3DERR_NOTAVAILABLE));
            }
        }
        // depth: surfaces and depth-stencil textures, not sampled textures
        assert!(check_device_format(0, SURFACE, f::D24S8).is_ok());
        assert!(check_device_format(0, TEXTURE, f::D24S8).is_err());
        assert!(check_device_format(usage::DEPTHSTENCIL, TEXTURE, f::D24S8).is_ok());
        assert!(check_device_format(usage::DEPTHSTENCIL, TEXTURE, f::D16_LOCKABLE).is_err());
        assert!(check_device_format(usage::DEPTHSTENCIL, SURFACE, f::D16_LOCKABLE).is_ok());
        assert!(check_device_format(usage::DEPTHSTENCIL, SURFACE, f::A8R8G8B8).is_err());
        assert!(check_device_format(usage::RENDERTARGET, SURFACE, f::D24S8).is_err());
        assert!(check_device_format(usage::RENDERTARGET, VOLUMETEXTURE, f::A8R8G8B8).is_err());
        // autogen: renderable plain formats generate; the others say D3DOK_NOAUTOGEN
        let ag = usage::AUTOGENMIPMAP;
        assert_eq!(
            check_device_format(ag, TEXTURE, f::X8R8G8B8),
            Ok(Support::Yes)
        );
        assert_eq!(
            check_device_format(ag, TEXTURE, f::A1R5G5B5),
            Ok(Support::NoAutogen)
        );
        assert_eq!(
            check_device_format(ag, TEXTURE, f::DXT1),
            Ok(Support::NoAutogen)
        );
        assert!(check_device_format(ag, VOLUMETEXTURE, f::X8R8G8B8).is_err());
        assert_eq!(
            check_device_format(ag, TEXTURE, f::A32B32G32R32F),
            Ok(Support::NoAutogen)
        );
        assert_eq!(
            check_device_format(ag, TEXTURE, f::A16B16G16R16F),
            Ok(Support::Yes)
        );
        assert!(check_device_format(ag | usage::DYNAMIC, TEXTURE, f::X8R8G8B8).is_err());
        assert!(check_device_format(usage::RENDERTARGET, SURFACE, f::NULL).is_ok());
        assert!(check_device_format(0, TEXTURE, f::NULL).is_err());
    }

    /// d3d9-tables-o.md OC-T5 (with OC-T4).
    #[test]
    fn surface_blocks_creation() {
        use pool::*;
        const C: Result<(), i32> = Ok(());
        const IC: Result<(), i32> = Err(D3DERR_INVALIDCALL);
        let surface_pools = [DEFAULT, SYSTEMMEM, SCRATCH];
        let texture_pools = [DEFAULT, MANAGED, SYSTEMMEM, SCRATCH];
        // OC-T5: DXT1 to DXT5 are whole blocks in every pool, scratch included
        for fmt in [f::DXT1, f::DXT2, f::DXT3, f::DXT4, f::DXT5] {
            for w in 1..=8 {
                for h in 1..=8 {
                    let want = if w % 4 == 0 && h % 4 == 0 { C } else { IC };
                    for p in surface_pools {
                        let at = format!("{fmt:#x} {w}x{h} pool {p}");
                        assert_eq!(create(Kind::Offscreen, fmt, p, 0, w, h), want, "{at}");
                    }
                    for p in texture_pools {
                        let at = format!("{fmt:#x} {w}x{h} pool {p}");
                        assert_eq!(create(Kind::Texture, fmt, p, 0, w, h), want, "{at}");
                    }
                }
                let want = if w % 4 == 0 { C } else { IC };
                for p in texture_pools {
                    let at = format!("cube {fmt:#x} edge {w} pool {p}");
                    assert_eq!(create(Kind::Cube, fmt, p, 0, w, w), want, "{at}");
                }
            }
        }
        // OC-T5: YUY2 and UYVY are not checked; only scratch creates them
        for fmt in [f::YUY2, f::UYVY] {
            for w in 1..=8 {
                for h in 1..=8 {
                    for p in surface_pools {
                        let want = if p == SCRATCH { C } else { IC };
                        let at = format!("{fmt:#x} {w}x{h} pool {p}");
                        assert_eq!(create(Kind::Offscreen, fmt, p, 0, w, h), want, "{at}");
                    }
                    for p in texture_pools {
                        let want = if p == SCRATCH { C } else { IC };
                        let at = format!("{fmt:#x} {w}x{h} pool {p}");
                        assert_eq!(create(Kind::Texture, fmt, p, 0, w, h), want, "{at}");
                    }
                }
                for p in texture_pools {
                    let want = if p == SCRATCH { C } else { IC };
                    assert_eq!(create(Kind::Cube, fmt, p, 0, w, w), want, "{fmt:#x} {w}");
                }
            }
        }
        // OC-T4: formats and pools
        assert_eq!(create(Kind::Offscreen, f::YUY2, DEFAULT, 0, 16, 16), IC);
        assert_eq!(create(Kind::Offscreen, f::YUY2, SYSTEMMEM, 0, 16, 16), IC);
        assert_eq!(create(Kind::Offscreen, f::YUY2, SCRATCH, 0, 16, 16), C);
        assert_eq!(create(Kind::Texture, f::YUY2, MANAGED, 0, 16, 16), IC);
        assert_eq!(create(Kind::Texture, f::YUY2, SCRATCH, 0, 16, 16), C);
        assert_eq!(create(Kind::RenderTarget, f::D24S8, DEFAULT, 0, 16, 16), IC);
        assert_eq!(
            create(Kind::DepthStencil, f::A8R8G8B8, DEFAULT, 0, 16, 16),
            IC
        );
        assert_eq!(create(Kind::RenderTarget, f::L8, DEFAULT, 0, 16, 16), IC);
        assert_eq!(create(Kind::Offscreen, f::D24S8, DEFAULT, 0, 16, 16), C);
        // OC-T4 (OC-4a): scratch creates the D3DFORMAT members outside table O-1, the other
        // pools refuse them; an unknown FOURCC and the value 200 are refused in scratch too
        for fmt in [f::L6V5U5, f::A2W10V10U10, f::CXV8U8, f::A1, f::S8_LOCKABLE] {
            for kind in [Kind::Offscreen, Kind::Texture] {
                for p in texture_pools {
                    let want = if p == SCRATCH { C } else { IC };
                    let at = format!("{kind:?} {fmt:#x} pool {p}");
                    assert_eq!(create(kind, fmt, p, 0, 16, 16), want, "{at}");
                }
            }
        }
        for fmt in [f::fourcc(b"ABCD"), 200] {
            for kind in [Kind::Offscreen, Kind::Texture] {
                assert_eq!(
                    create(kind, fmt, SCRATCH, 0, 16, 16),
                    IC,
                    "{kind:?} {fmt:#x}"
                );
            }
        }
        // OC-T4 (OC-4b): NULL
        assert_eq!(create(Kind::RenderTarget, f::NULL, DEFAULT, 0, 16, 16), C);
        assert_eq!(
            create(Kind::Texture, f::NULL, DEFAULT, usage::RENDERTARGET, 16, 16),
            C
        );
        assert_eq!(create(Kind::Texture, f::NULL, DEFAULT, 0, 16, 16), IC);
        assert_eq!(
            create(Kind::Cube, f::NULL, DEFAULT, usage::RENDERTARGET, 16, 16),
            IC
        );
        assert_eq!(create(Kind::Offscreen, f::NULL, DEFAULT, 0, 16, 16), IC);
        for kind in [Kind::Texture, Kind::Cube, Kind::Offscreen] {
            for u in [0, usage::RENDERTARGET] {
                assert_eq!(
                    create(kind, f::NULL, SCRATCH, u, 16, 16),
                    IC,
                    "{kind:?} {u}"
                );
            }
        }
        // OC-T4 (OC-4c): INTZ with and without VMMATE_D3D9_MSAA
        let intz = |p, u, on| {
            check_create_ext(
                &CreateDesc {
                    kind: Kind::Texture,
                    format: f::INTZ,
                    pool: p,
                    usage: u,
                    width: 16,
                    height: 16,
                    depth: 1,
                    levels: 1,
                    ex: false,
                },
                format::Ext::msaa(on),
            )
        };
        assert_eq!(intz(DEFAULT, usage::DEPTHSTENCIL, true), C);
        assert_eq!(intz(SCRATCH, 0, true), IC);
        assert_eq!(intz(MANAGED, 0, true), IC);
        for (p, u) in [(DEFAULT, usage::DEPTHSTENCIL), (SCRATCH, 0), (MANAGED, 0)] {
            assert_eq!(intz(p, u, false), IC, "pool {p} usage {u:#x}");
        }
    }

    /// d3d9-tables-o.md OC-T5a.
    #[test]
    fn volume_blocks_creation() {
        use pool::*;
        for fmt in [f::DXT1, f::DXT3, f::DXT5] {
            for p in [DEFAULT, MANAGED, SYSTEMMEM, SCRATCH] {
                for ((w, h, d), ok) in [
                    ((1, 1, 1), false),
                    ((2, 3, 5), false),
                    ((4, 4, 3), true),
                    ((8, 8, 8), true),
                    ((4, 8, 7), true),
                ] {
                    let want = if ok { Ok(()) } else { Err(D3DERR_INVALIDCALL) };
                    let at = format!("{fmt:#x} {w}x{h}x{d} pool {p}");
                    assert_eq!(volume(fmt, p, w, h, d), want, "{at}");
                }
            }
        }
        assert_eq!(volume(f::YUY2, SCRATCH, 24, 8, 8), Ok(()));
        assert_eq!(volume(f::YUY2, MANAGED, 24, 8, 8), Err(D3DERR_INVALIDCALL));
    }

    /// d3d9-tables-o.md OC-T6a, OC-T7, OC-T8: every cell of OC-6a's table for textures and
    /// cube textures (16 x 16, one level, colour = X8R8G8B8, depth = D24S8) on a Direct3D 9Ex
    /// device and without one, its surface and volume sentences, the `Usage` argument of the
    /// three `Ex` surface methods (OC-7) and buffers (OC-8). The table's depth cells for
    /// system memory and scratch with usage 0, and the scratch offscreen plain surface in a
    /// depth format, are IC since Windows run 10 (OC-6 withdrawn, OC-4d). OC-7's WRITEONLY and
    /// AUTOGENMIPMAP and OC-8's managed + dynamic are IC since Windows run 10; OC-7's 0x800 is
    /// NEEDS-SOURCE, retained.
    #[test]
    fn d3d9ex_resource_access() {
        use pool::*;
        use usage::{DEPTHSTENCIL as DS, DYNAMIC as DY, RENDERTARGET as RT};
        const C: Result<(), i32> = Ok(());
        const IC: Result<(), i32> = Err(D3DERR_INVALIDCALL);
        let (colour, depth) = (f::X8R8G8B8, f::D24S8);
        let make = |kind, format, pool_, usage_, ex| {
            check_create(&CreateDesc {
                kind,
                format,
                pool: pool_,
                usage: usage_,
                width: 16,
                height: 16,
                depth: if kind == Kind::Volume { 16 } else { 1 },
                levels: 1,
                ex,
            })
        };
        // OC-6a's rows on a Direct3D 9Ex device: pool, usage, colour, depth
        let rows = [
            (DEFAULT, 0, C, IC),
            (DEFAULT, RT, C, IC),
            (DEFAULT, DS, IC, C),
            (DEFAULT, DY, C, IC),
            (DEFAULT, DY | RT, IC, IC),
            (DEFAULT, DY | DS, IC, IC),
            (MANAGED, 0, IC, IC),
            (MANAGED, RT, IC, IC),
            (MANAGED, DS, IC, IC),
            (MANAGED, DY, IC, IC),
            (SYSTEMMEM, 0, C, IC),
            (SYSTEMMEM, RT, IC, IC),
            (SYSTEMMEM, DS, IC, IC),
            (SCRATCH, 0, C, IC),
            (SCRATCH, RT, IC, IC),
            (SCRATCH, DS, IC, IC),
            (SCRATCH, DY, IC, IC),
        ];
        for ex in [true, false] {
            for kind in [Kind::Texture, Kind::Cube] {
                for (p, u, c, d) in rows {
                    // without Direct3D 9Ex the managed rows read as the system-memory rows do
                    // for colour (C with usage 0, IC with a bind usage or DYNAMIC), IC for depth
                    let (c, d) = if !ex && p == MANAGED {
                        (if u == 0 { C } else { IC }, IC)
                    } else {
                        (c, d)
                    };
                    let at = format!("{kind:?} pool {p} usage {u:#x} ex {ex}");
                    assert_eq!(make(kind, colour, p, u, ex), c, "colour, {at}");
                    assert_eq!(make(kind, depth, p, u, ex), d, "depth, {at}");
                }
            }
            // surfaces: a render target, a depth buffer, an offscreen plain surface
            assert_eq!(make(Kind::RenderTarget, colour, DEFAULT, 0, ex), C);
            assert_eq!(make(Kind::RenderTarget, depth, DEFAULT, 0, ex), IC);
            assert_eq!(make(Kind::DepthStencil, depth, DEFAULT, 0, ex), C);
            assert_eq!(make(Kind::DepthStencil, colour, DEFAULT, 0, ex), IC);
            for fmt in [colour, depth] {
                assert_eq!(make(Kind::Offscreen, fmt, MANAGED, 0, ex), IC);
                for p in [DEFAULT, SYSTEMMEM, SCRATCH] {
                    // OC-4d: the scratch pool refuses a depth format of row j
                    let want = if fmt == depth && p == SCRATCH { IC } else { C };
                    assert_eq!(make(Kind::Offscreen, fmt, p, 0, ex), want, "{fmt} pool {p}");
                }
            }
            // volume textures (depth): refused in every pool (OC-4, OC-4d)
            for p in [DEFAULT, SYSTEMMEM, SCRATCH] {
                assert_eq!(make(Kind::Volume, depth, p, 0, ex), IC, "pool {p}");
            }
            // volume textures (colour)
            assert_eq!(make(Kind::Volume, colour, DEFAULT, 0, ex), C);
            assert_eq!(make(Kind::Volume, colour, DEFAULT, DY, ex), C);
            assert_eq!(make(Kind::Volume, colour, DEFAULT, RT, ex), IC);
            assert_eq!(
                make(Kind::Volume, colour, MANAGED, 0, ex),
                if ex { IC } else { C }
            );
        }
        // OC-T7: the Usage argument of the three Ex surface methods on a Direct3D 9Ex device,
        // checked as the device does: the argument first, then the creation with the method's
        // own bind usage added (an offscreen plain surface is created with usage 0)
        let ex_surface = |kind, format, usage_: u32| {
            check_ex_surface_usage(usage_).and_then(|()| {
                let own = match kind {
                    Kind::RenderTarget => RT | usage_,
                    Kind::DepthStencil => DS | usage_,
                    _ => 0,
                };
                make(kind, format, DEFAULT, own, true)
            })
        };
        for (kind, fmt) in [
            (Kind::RenderTarget, colour),
            (Kind::DepthStencil, depth),
            (Kind::Offscreen, colour),
        ] {
            assert_eq!(ex_surface(kind, fmt, 0), C, "{kind:?}");
            for u in [RT, DS, DY, usage::WRITEONLY, usage::AUTOGENMIPMAP] {
                assert_eq!(ex_surface(kind, fmt, u), IC, "{kind:?} usage {u:#x}");
            }
            assert_eq!(ex_surface(kind, fmt, 0x800), C, "{kind:?}");
        }
        // OC-T8: vertex and index buffers
        assert_eq!(check_buffer(SCRATCH, 0, false), IC);
        assert_eq!(check_buffer(4, 0, false), IC);
        assert_eq!(check_buffer(0x7fff_ffff, 0, true), IC);
        assert_eq!(check_buffer(MANAGED, 0, true), IC);
        assert_eq!(check_buffer(MANAGED, 0, false), C);
        assert_eq!(check_buffer(MANAGED, DY, false), IC);
        assert_eq!(check_buffer(MANAGED, DY | usage::WRITEONLY, false), IC);
        assert_eq!(check_buffer(DEFAULT, DY, true), C);
        assert_eq!(check_buffer(DEFAULT, RT, false), IC);
        assert_eq!(check_buffer(SYSTEMMEM, DS, false), IC);
        assert_eq!(check_buffer(SYSTEMMEM, 0, true), C);
    }

    /// d3d9-tables-o.md OC-T6 as amended with Windows run 10 (OC-4d; OC-6 is withdrawn): a
    /// depth format of table O-1's row j is refused as a texture, cube texture and volume
    /// texture with usage 0 in all four pools and as an offscreen plain surface in scratch;
    /// the lockable depth formats of row k are created in scratch in all four kinds.
    #[test]
    fn oc_t6_depth_formats_without_depth_usage() {
        use pool::*;
        let inv = Err(D3DERR_INVALIDCALL);
        let row_j = [
            f::D24S8,
            f::D16,
            f::D32,
            f::D24X8,
            f::D24FS8,
            f::D24X4S4,
            f::D15S1,
        ];
        for fmt in row_j {
            for p in [DEFAULT, MANAGED, SYSTEMMEM, SCRATCH] {
                for kind in [Kind::Texture, Kind::Cube] {
                    assert_eq!(create(kind, fmt, p, 0, 16, 16), inv, "{kind:?} {fmt} {p}");
                }
                assert_eq!(volume(fmt, p, 16, 16, 16), inv, "{fmt} {p}");
            }
            assert_eq!(
                create(Kind::Offscreen, fmt, SCRATCH, 0, 16, 16),
                inv,
                "{fmt}"
            );
            // system memory follows CheckDeviceFormat (OC-4), also with D3DUSAGE_DYNAMIC
            for kind in [Kind::Texture, Kind::Cube] {
                assert_eq!(create(kind, fmt, SYSTEMMEM, usage::DYNAMIC, 16, 16), inv);
                assert_eq!(
                    create(kind, fmt, SYSTEMMEM, usage::DEPTHSTENCIL, 16, 16),
                    inv
                );
            }
            // table O-1 row j still offers it as a surface where the device is asked
            assert_eq!(
                create(Kind::Offscreen, fmt, DEFAULT, 0, 16, 16),
                Ok(()),
                "{fmt}"
            );
        }
        for fmt in [f::D16_LOCKABLE, f::D32F_LOCKABLE] {
            for kind in [Kind::Texture, Kind::Cube, Kind::Offscreen] {
                assert_eq!(
                    create(kind, fmt, SCRATCH, 0, 16, 16),
                    Ok(()),
                    "{kind:?} {fmt}"
                );
            }
            assert_eq!(volume(fmt, SCRATCH, 16, 16, 16), Ok(()), "{fmt}");
            // outside scratch a texture needs the device's answer (OC-4, OF-12)
            for p in [DEFAULT, MANAGED, SYSTEMMEM] {
                assert_eq!(create(Kind::Texture, fmt, p, 0, 16, 16), inv, "{fmt} {p}");
            }
            // and scratch takes no bind usage (OC-3)
            assert_eq!(
                create(Kind::Texture, fmt, SCRATCH, usage::DEPTHSTENCIL, 16, 16),
                inv
            );
        }
        // OC-1's zero dimension still applies in scratch
        assert_eq!(
            create(Kind::Texture, f::D16_LOCKABLE, SCRATCH, 0, 0, 16),
            inv
        );
    }

    #[test]
    fn texture_usage_rules() {
        use pool::*;
        use usage::*;
        let inv = Err(D3DERR_INVALIDCALL);
        assert_eq!(
            create(Kind::Texture, f::A8R8G8B8, MANAGED, WRITEONLY, 128, 128),
            inv
        );
        assert_eq!(
            create(Kind::Texture, f::A8R8G8B8, SYSTEMMEM, AUTOGENMIPMAP, 64, 64),
            inv
        );
        assert_eq!(
            create(Kind::Texture, f::A8R8G8B8, MANAGED, AUTOGENMIPMAP, 64, 64),
            Ok(())
        );
        assert_eq!(
            create(Kind::Texture, f::A8R8G8B8, SCRATCH, DYNAMIC, 64, 64),
            inv
        );
        assert_eq!(
            create(Kind::Texture, f::A8R8G8B8, MANAGED, DYNAMIC, 64, 64),
            inv
        );
        assert_eq!(create(Kind::Texture, f::A8R8G8B8, DEFAULT, 0, 0, 64), inv);
        assert_eq!(create(Kind::Texture, f::A8R8G8B8, 4, 0, 64, 64), inv);
        assert_eq!(
            create(Kind::Offscreen, f::A8R8G8B8, MANAGED, 0, 64, 64),
            inv
        );
        assert_eq!(
            create(Kind::Texture, f::NULL, DEFAULT, RENDERTARGET, 64, 64),
            Ok(())
        );
        assert_eq!(
            create(Kind::RenderTarget, f::NULL, DEFAULT, 0, 64, 64),
            Ok(())
        );
        assert_eq!(create(Kind::Offscreen, f::NULL, DEFAULT, 0, 64, 64), inv);
        assert_eq!(create(Kind::Texture, 12345, SCRATCH, 0, 64, 64), inv);
    }

    /// d3d9-tables-o.md OC-9 (OC-T9).
    #[test]
    fn shared_handles() {
        use pool::*;
        const IC: Result<(), i32> = Err(D3DERR_INVALIDCALL);
        const NA: Result<(), i32> = Err(D3DERR_NOTAVAILABLE);
        let pools = [DEFAULT, MANAGED, SYSTEMMEM, SCRATCH, 4];
        // without Direct3D 9Ex, with *pSharedHandle NULL and pointing at memory
        for set in [false, true] {
            for t in [
                Shared::Texture,
                Shared::Cube,
                Shared::Volume,
                Shared::Offscreen,
                Shared::Target,
            ] {
                for p in pools {
                    assert_eq!(check_shared(t, p, 1, set, false), IC, "{t:?} pool {p}");
                }
            }
            for (p, want) in [
                (DEFAULT, NA),
                (MANAGED, NA),
                (SYSTEMMEM, NA),
                (SCRATCH, IC),
                (4, IC),
            ] {
                assert_eq!(check_shared(Shared::Buffer, p, 1, set, false), want, "{p}");
            }
        }
        // Direct3D 9Ex
        for t in [
            Shared::Texture,
            Shared::Cube,
            Shared::Volume,
            Shared::Offscreen,
            Shared::Target,
        ] {
            assert_eq!(check_shared(t, DEFAULT, 1, false, true), Ok(()), "{t:?}");
        }
        for (p, want) in [
            (DEFAULT, NA),
            (SYSTEMMEM, NA),
            (MANAGED, IC),
            (SCRATCH, IC),
            (4, IC),
        ] {
            assert_eq!(check_shared(Shared::Buffer, p, 1, true, true), want, "{p}");
        }
        assert_eq!(
            check_shared(Shared::Texture, SYSTEMMEM, 1, true, true),
            Ok(())
        );
        for levels in [0, 2] {
            assert_eq!(
                check_shared(Shared::Texture, SYSTEMMEM, levels, true, true),
                IC
            );
        }
        assert_eq!(
            check_shared(Shared::Offscreen, SYSTEMMEM, 1, true, true),
            Ok(())
        );
        assert_eq!(check_shared(Shared::Texture, SYSTEMMEM, 1, false, true), IC);
        assert_eq!(
            check_shared(Shared::Offscreen, SYSTEMMEM, 1, false, true),
            IC
        );
        for p in [MANAGED, SCRATCH] {
            assert_eq!(check_shared(Shared::Texture, p, 1, true, true), IC);
        }
        for t in [Shared::Cube, Shared::Volume] {
            assert_eq!(check_shared(t, SYSTEMMEM, 1, true, true), IC);
        }
        assert_eq!(check_shared(Shared::Offscreen, SCRATCH, 1, true, true), IC);
    }

    /// d3d9-tables-n.md NP-T1's table.
    #[test]
    fn swap_chain_shapes() {
        use swap::*;
        let ok = |e, n| check_swap_chain(e, n, true).is_ok();
        assert!(!ok(0, 1));
        for e in [DISCARD, FLIP, COPY, FLIPEX] {
            assert!(ok(e, 1));
        }
        assert!(ok(COPY, 0) && !ok(COPY, 2));
        assert!(ok(DISCARD, 2) && ok(FLIP, 2));
        assert!(!ok(FLIPEX + 1, 1));
        assert!(ok(DISCARD, 30) && !ok(DISCARD, 31) && ok(FLIP, 30) && !ok(FLIP, 31));
        assert!(check_swap_chain(FLIPEX, 1, false).is_err());
        assert!(!ok(OVERLAY, 1), "OVERLAY refused on 9Ex (NP-1, WIN)");
        assert!(check_swap_chain(OVERLAY, 1, false).is_err());
        assert!(check_swap_chain(DISCARD, 3, false).is_ok());
        assert!(check_swap_chain(DISCARD, 4, false).is_err());
    }

    /// d3d9-tables-n.md NP-T2 (NP-4, Windows run 10 for the windowed set).
    #[test]
    fn present_intervals() {
        for i in [0, 1, 0x8000_0000] {
            assert!(check_present_interval(i, false).is_ok(), "{i:#x}");
            assert!(check_present_interval(i, true).is_ok(), "{i:#x} windowed");
        }
        for i in [2, 4, 8] {
            assert!(check_present_interval(i, false).is_ok(), "{i:#x}");
            assert!(check_present_interval(i, true).is_err(), "{i:#x} windowed");
        }
        for i in [3, 5, 6, 7, 9, 16, 0x8000_0001] {
            assert!(check_present_interval(i, false).is_err(), "{i:#x}");
            assert!(check_present_interval(i, true).is_err(), "{i:#x} windowed");
        }
    }

    #[test]
    fn format_conversions() {
        let ok = |s, d| check_format_conversion(0, devtype::HAL, s, d).is_ok();
        assert!(ok(f::X8R8G8B8, f::A8R8G8B8));
        assert!(ok(f::A8R8G8B8, f::X8R8G8B8));
        assert!(ok(f::R5G6B5, f::X8R8G8B8));
        assert!(!ok(f::R32F, f::R16F));
        assert!(ok(f::L8, f::L8));
        assert!(ok(200, 200));
        assert!(ok(f::DXT1, f::DXT1));
        for (s, d) in [
            (f::X8R8G8B8, f::L8),
            (f::A8, f::L8),
            (f::A8L8, f::L8),
            (f::L16, f::L8),
            (f::L8, f::A8),
            (f::L8, f::L16),
            (f::L8, f::A8L8),
        ] {
            assert!(!ok(s, d), "{s:#x} -> {d:#x}");
        }
        // CPU-only formats have no executor conversion (yet)
        assert!(!ok(f::YUY2, f::X8R8G8B8));
        assert!(!ok(f::D24S8, f::X8R8G8B8));
        // d3d9-tables-o.md OS-5 (OS-T5): adapter 1, the software device type, UNKNOWN
        for (s, d) in [
            (f::L8, f::L8),
            (f::X8R8G8B8, f::A8R8G8B8),
            (f::YUY2, f::YUY2),
        ] {
            assert_eq!(
                check_format_conversion(1, devtype::HAL, s, d),
                Err(D3DERR_INVALIDCALL)
            );
        }
        assert_eq!(
            check_format_conversion(0, devtype::SW, f::X8R8G8B8, f::A8R8G8B8),
            Err(D3DERR_NOTAVAILABLE)
        );
        for (s, d) in [
            (f::UNKNOWN, f::UNKNOWN),
            (f::UNKNOWN, f::X8R8G8B8),
            (f::X8R8G8B8, f::UNKNOWN),
        ] {
            assert_eq!(
                check_format_conversion(0, devtype::HAL, s, d),
                Err(D3DERR_INVALIDCALL)
            );
        }
    }

    #[test]
    fn clip_plane_indices_clamp() {
        assert_eq!(clip_plane_slot(0), 0);
        assert_eq!(clip_plane_slot(5), 5);
        assert_eq!(clip_plane_slot(6), 5);
        assert_eq!(clip_plane_slot(u32::MAX), 5);
    }

    /// d3d9-tables-o.md OS-T1.
    #[test]
    fn stretch_rules() {
        use StretchEnd as E;
        use pool::*;
        let kinds = [
            E::Texture,
            E::RenderTarget,
            E::Offscreen,
            E::DepthStencil,
            E::DepthTexture,
        ];
        // OS-1's table: rows the source (T, RT, OP, DS, DT), columns the destination
        let yes = [
            [false, true, false, false, false],
            [false, true, false, false, false],
            [false, true, true, false, false],
            [false, false, false, true, false],
            [false, false, false, false, false],
        ];
        for (i, s) in kinds.into_iter().enumerate() {
            for (j, d) in kinds.into_iter().enumerate() {
                assert_eq!(
                    check_stretch(s, DEFAULT, d, DEFAULT, true, false).is_ok(),
                    yes[i][j],
                    "{s:?} to {d:?}"
                );
            }
        }
        // OP to OP: a copy between rectangles of one size, not a stretch with POINT or LINEAR
        assert_eq!(
            check_stretch(E::Offscreen, DEFAULT, E::Offscreen, DEFAULT, true, false),
            Ok(())
        );
        assert_eq!(
            check_stretch(E::Offscreen, DEFAULT, E::Offscreen, DEFAULT, true, true),
            Err(D3DERR_INVALIDCALL)
        );
        let pools = [DEFAULT, MANAGED, SYSTEMMEM, SCRATCH];
        for (s, d) in [
            (E::Texture, E::RenderTarget),
            (E::Offscreen, E::Offscreen),
            (E::Offscreen, E::RenderTarget),
            (E::RenderTarget, E::RenderTarget),
        ] {
            for sp in pools {
                for dp in pools {
                    assert_eq!(
                        check_stretch(s, sp, d, dp, true, false).is_ok(),
                        sp == DEFAULT && dp == DEFAULT,
                        "{s:?} pool {sp} to {d:?} pool {dp}"
                    );
                }
            }
        }
        // a device without D3DDEVCAPS2_CAN_STRETCHRECT_FROM_TEXTURES
        assert_eq!(
            check_stretch(E::Texture, DEFAULT, E::RenderTarget, DEFAULT, false, false),
            Err(D3DERR_INVALIDCALL)
        );
    }

    /// d3d9-tables-o.md OL-T2 (with OL-T3).
    #[test]
    fn getdc_formats() {
        use pool::*;
        for fmt in [
            f::R5G6B5,
            f::X1R5G5B5,
            f::R8G8B8,
            f::X8R8G8B8,
            f::A8R8G8B8,
            f::A1R5G5B5,
        ] {
            assert!(dc_format(fmt, SYSTEMMEM), "{fmt:#x}");
        }
        for fmt in [
            f::A2R10G10B10,
            f::A8B8G8R8,
            f::R3G3B2,
            f::P8,
            f::L8,
            f::A8L8,
            f::V8U8,
            f::Q8W8V8U8,
            f::DXT1,
            f::DXT5,
        ] {
            assert!(!dc_format(fmt, SYSTEMMEM), "{fmt:#x}");
        }
        // OL-T3 (OL-3a): a scratch X8R8G8B8 offscreen surface or texture level
        assert!(!dc_format(f::X8R8G8B8, SCRATCH));
    }

    /// d3d9-tables-o.md OS-4: only system memory -> default pool.
    #[test]
    fn update_texture_pools() {
        use pool::*;
        for src in [DEFAULT, MANAGED, SYSTEMMEM, SCRATCH] {
            for dst in [DEFAULT, MANAGED, SYSTEMMEM, SCRATCH] {
                let ok = src == SYSTEMMEM && dst == DEFAULT;
                assert_eq!(check_update_texture(src, dst).is_ok(), ok, "{src} -> {dst}");
            }
        }
    }

    /// `check_update_surface`: pools, formats, depth, containment, block grids and `i32` extremes.
    #[test]
    fn update_surface_rules() {
        use pool::*;
        const IC: Result<([i32; 4], [i32; 2]), i32> = Err(D3DERR_INVALIDCALL);
        let end = |d3dfmt, depth, pool, size| {
            let fmt = format::info(d3dfmt).unwrap();
            SurfaceEnd {
                d3dfmt,
                depth,
                pool,
                size,
                block: [fmt.block_w, fmt.block_h],
            }
        };
        let sys = |w, h| end(f::A8R8G8B8, false, SYSTEMMEM, [w, h]);
        let def = |w, h| end(f::A8R8G8B8, false, DEFAULT, [w, h]);
        let dxt = |fmt, p, w, h| end(fmt, false, p, [w, h]);
        let yuy2 = |p, w, h| end(f::YUY2, false, p, [w, h]);

        for sp in [DEFAULT, MANAGED, SYSTEMMEM, SCRATCH] {
            for dp in [DEFAULT, MANAGED, SYSTEMMEM, SCRATCH] {
                let want = if sp == DEFAULT || dp != DEFAULT {
                    IC
                } else {
                    Ok(([0, 0, 16, 16], [0, 0]))
                };
                assert_eq!(
                    check_update_surface(
                        end(f::A8R8G8B8, false, sp, [16, 16]),
                        end(f::A8R8G8B8, false, dp, [16, 16]),
                        None,
                        None,
                    ),
                    want,
                    "pool {sp} -> {dp}"
                );
            }
        }

        let ok = |sr, dp| Ok((sr, dp));
        let cases = [
            (
                "null/null equal",
                sys(16, 16),
                def(16, 16),
                None,
                None,
                ok([0, 0, 16, 16], [0, 0]),
            ),
            (
                "null/null smaller src",
                sys(8, 8),
                def(16, 16),
                None,
                None,
                ok([0, 0, 8, 8], [0, 0]),
            ),
            (
                "null/null larger src",
                sys(16, 16),
                def(8, 8),
                None,
                None,
                IC,
            ),
            (
                "null rect with point",
                sys(8, 8),
                def(16, 16),
                None,
                Some([8, 8]),
                ok([0, 0, 8, 8], [8, 8]),
            ),
            (
                "null rect point past dst",
                sys(8, 8),
                def(16, 16),
                None,
                Some([9, 8]),
                IC,
            ),
            (
                "rect with null point",
                sys(16, 16),
                def(8, 8),
                Some([4, 4, 12, 12]),
                None,
                ok([4, 4, 12, 12], [0, 0]),
            ),
            (
                "rect and point",
                sys(16, 16),
                def(16, 16),
                Some([4, 4, 12, 12]),
                Some([2, 3]),
                ok([4, 4, 12, 12], [2, 3]),
            ),
            (
                "format mismatch null/null",
                end(f::X8R8G8B8, false, SYSTEMMEM, [16, 16]),
                def(16, 16),
                None,
                None,
                IC,
            ),
            (
                "format mismatch with rect",
                end(f::R5G6B5, false, SYSTEMMEM, [16, 16]),
                def(16, 16),
                Some([0, 0, 4, 4]),
                Some([0, 0]),
                IC,
            ),
            (
                "depth both",
                end(f::D24S8, true, SYSTEMMEM, [16, 16]),
                end(f::D24S8, true, DEFAULT, [16, 16]),
                None,
                None,
                IC,
            ),
            (
                "depth src only",
                end(f::A8R8G8B8, true, SYSTEMMEM, [16, 16]),
                def(16, 16),
                None,
                None,
                IC,
            ),
            (
                "depth dst only",
                sys(16, 16),
                end(f::A8R8G8B8, true, DEFAULT, [16, 16]),
                None,
                None,
                IC,
            ),
            (
                "cpu-only format",
                yuy2(SCRATCH, 16, 16),
                yuy2(DEFAULT, 16, 16),
                Some([2, 1, 6, 5]),
                Some([4, 1]),
                ok([2, 1, 6, 5], [4, 1]),
            ),
            (
                "yuy2 odd-width whole",
                yuy2(SYSTEMMEM, 7, 4),
                yuy2(DEFAULT, 7, 4),
                None,
                None,
                ok([0, 0, 7, 4], [0, 0]),
            ),
            (
                "yuy2 odd left",
                yuy2(SYSTEMMEM, 16, 16),
                yuy2(DEFAULT, 16, 16),
                Some([1, 0, 8, 8]),
                Some([0, 0]),
                IC,
            ),
            (
                "yuy2 odd point",
                yuy2(SYSTEMMEM, 16, 16),
                yuy2(DEFAULT, 16, 16),
                Some([0, 0, 8, 8]),
                Some([1, 0]),
                IC,
            ),
            (
                "yuy2 odd right inside",
                yuy2(SYSTEMMEM, 16, 16),
                yuy2(DEFAULT, 16, 16),
                Some([0, 0, 7, 8]),
                Some([0, 0]),
                IC,
            ),
            (
                "yuy2 odd right at edge",
                yuy2(SYSTEMMEM, 7, 4),
                yuy2(DEFAULT, 7, 4),
                Some([2, 1, 7, 3]),
                Some([2, 1]),
                ok([2, 1, 7, 3], [2, 1]),
            ),
            (
                "yuy2 odd right at src edge mid-dst",
                yuy2(SYSTEMMEM, 7, 4),
                yuy2(DEFAULT, 8, 4),
                Some([2, 1, 7, 3]),
                Some([2, 1]),
                IC,
            ),
            (
                "empty width",
                sys(16, 16),
                def(16, 16),
                Some([4, 4, 4, 8]),
                None,
                IC,
            ),
            (
                "empty height",
                sys(16, 16),
                def(16, 16),
                Some([4, 4, 8, 4]),
                None,
                IC,
            ),
            (
                "empty zero",
                sys(16, 16),
                def(16, 16),
                Some([0, 0, 0, 0]),
                None,
                IC,
            ),
            (
                "inverted x",
                sys(16, 16),
                def(16, 16),
                Some([8, 0, 4, 4]),
                None,
                IC,
            ),
            (
                "inverted y",
                sys(16, 16),
                def(16, 16),
                Some([0, 8, 4, 4]),
                None,
                IC,
            ),
            (
                "neg src left",
                sys(16, 16),
                def(16, 16),
                Some([-1, 0, 4, 4]),
                None,
                IC,
            ),
            (
                "neg src top",
                sys(16, 16),
                def(16, 16),
                Some([0, -1, 4, 4]),
                None,
                IC,
            ),
            (
                "neg dst x",
                sys(16, 16),
                def(16, 16),
                Some([0, 0, 4, 4]),
                Some([-1, 0]),
                IC,
            ),
            (
                "neg dst y",
                sys(16, 16),
                def(16, 16),
                Some([0, 0, 4, 4]),
                Some([0, -1]),
                IC,
            ),
            (
                "past src right",
                sys(16, 16),
                def(32, 32),
                Some([0, 0, 17, 16]),
                None,
                IC,
            ),
            (
                "past src bottom",
                sys(16, 16),
                def(32, 32),
                Some([0, 0, 16, 17]),
                None,
                IC,
            ),
            (
                "past dst right",
                sys(16, 16),
                def(16, 16),
                Some([0, 0, 8, 8]),
                Some([9, 0]),
                IC,
            ),
            (
                "past dst bottom",
                sys(16, 16),
                def(16, 16),
                Some([0, 0, 8, 8]),
                Some([0, 9]),
                IC,
            ),
            ("zero src width", sys(0, 16), def(16, 16), None, None, IC),
            ("zero dst height", sys(16, 16), def(16, 0), None, None, IC),
            (
                "dxt aligned sub",
                dxt(f::DXT1, SYSTEMMEM, 16, 16),
                dxt(f::DXT1, DEFAULT, 16, 16),
                Some([4, 4, 12, 12]),
                Some([4, 8]),
                ok([4, 4, 12, 12], [4, 8]),
            ),
            (
                "dxt left off grid",
                dxt(f::DXT1, SYSTEMMEM, 16, 16),
                dxt(f::DXT1, DEFAULT, 16, 16),
                Some([1, 0, 8, 8]),
                Some([0, 0]),
                IC,
            ),
            (
                "dxt top off grid",
                dxt(f::DXT2, SYSTEMMEM, 16, 16),
                dxt(f::DXT2, DEFAULT, 16, 16),
                Some([0, 2, 8, 8]),
                Some([0, 0]),
                IC,
            ),
            (
                "dxt right off grid",
                dxt(f::DXT3, SYSTEMMEM, 16, 16),
                dxt(f::DXT3, DEFAULT, 16, 16),
                Some([0, 0, 6, 8]),
                Some([0, 0]),
                IC,
            ),
            (
                "dxt bottom off grid",
                dxt(f::DXT4, SYSTEMMEM, 16, 16),
                dxt(f::DXT4, DEFAULT, 16, 16),
                Some([0, 0, 8, 7]),
                Some([0, 0]),
                IC,
            ),
            (
                "dxt dst x off grid",
                dxt(f::DXT5, SYSTEMMEM, 16, 16),
                dxt(f::DXT5, DEFAULT, 16, 16),
                Some([0, 0, 8, 8]),
                Some([2, 0]),
                IC,
            ),
            (
                "ati dst y off grid",
                dxt(f::ATI1, SYSTEMMEM, 16, 16),
                dxt(f::ATI1, DEFAULT, 16, 16),
                Some([0, 0, 8, 8]),
                Some([0, 3]),
                IC,
            ),
            (
                "dxt 2x2 mip",
                dxt(f::DXT1, SYSTEMMEM, 2, 2),
                dxt(f::DXT1, DEFAULT, 2, 2),
                None,
                None,
                ok([0, 0, 2, 2], [0, 0]),
            ),
            (
                "dxt 1x1 mip",
                dxt(f::DXT5, SYSTEMMEM, 1, 1),
                dxt(f::DXT5, DEFAULT, 1, 1),
                None,
                None,
                ok([0, 0, 1, 1], [0, 0]),
            ),
            (
                "dxt 6x6 edge to 6x6",
                dxt(f::ATI1, SYSTEMMEM, 6, 6),
                dxt(f::ATI1, DEFAULT, 6, 6),
                Some([4, 4, 6, 6]),
                Some([4, 4]),
                ok([4, 4, 6, 6], [4, 4]),
            ),
            (
                "dxt 6x6 edge to 10x10 edge",
                dxt(f::ATI2, SYSTEMMEM, 6, 6),
                dxt(f::ATI2, DEFAULT, 10, 10),
                Some([4, 4, 6, 6]),
                Some([8, 8]),
                ok([4, 4, 6, 6], [8, 8]),
            ),
            (
                "dxt 6x6 edge mid-8x8",
                dxt(f::ATI1, SYSTEMMEM, 6, 6),
                dxt(f::ATI1, DEFAULT, 8, 8),
                Some([4, 4, 6, 6]),
                Some([4, 4]),
                IC,
            ),
            (
                "dxt 2x2 into 4x4",
                dxt(f::DXT1, SYSTEMMEM, 2, 2),
                dxt(f::DXT1, DEFAULT, 4, 4),
                None,
                None,
                IC,
            ),
            (
                "i32::MIN src left",
                sys(16, 16),
                def(16, 16),
                Some([i32::MIN, 0, 4, 4]),
                None,
                IC,
            ),
            (
                "i32::MIN src top",
                sys(16, 16),
                def(16, 16),
                Some([0, i32::MIN, 4, 4]),
                None,
                IC,
            ),
            (
                "i32::MIN..MAX src",
                sys(u32::MAX, u32::MAX),
                def(u32::MAX, u32::MAX),
                Some([i32::MIN, i32::MIN, i32::MAX, i32::MAX]),
                None,
                IC,
            ),
            (
                "i32::MAX src right",
                sys(16, 16),
                def(16, 16),
                Some([0, 0, i32::MAX, 4]),
                None,
                IC,
            ),
            (
                "i32::MAX dst x overflow",
                sys(16, 16),
                def(u32::MAX, 16),
                Some([0, 0, 4, 4]),
                Some([i32::MAX, 0]),
                IC,
            ),
            (
                "i32::MAX dst y overflow",
                sys(16, 16),
                def(16, u32::MAX),
                Some([0, 0, 4, 4]),
                Some([0, i32::MAX]),
                IC,
            ),
            (
                "i32::MIN dst x",
                sys(16, 16),
                def(16, 16),
                Some([0, 0, 4, 4]),
                Some([i32::MIN, 0]),
                IC,
            ),
            (
                "i32::MIN dst y",
                sys(16, 16),
                def(16, 16),
                Some([0, 0, 4, 4]),
                Some([0, i32::MIN]),
                IC,
            ),
            (
                "i32::MAX width plus 1",
                sys(u32::MAX, 16),
                def(u32::MAX, 16),
                Some([0, 0, i32::MAX, 4]),
                Some([1, 0]),
                IC,
            ),
            (
                "u32::MAX null rect",
                sys(u32::MAX, 16),
                def(u32::MAX, 16),
                None,
                None,
                IC,
            ),
            (
                "i32::MAX exact fit",
                sys(i32::MAX as u32, 16),
                def(i32::MAX as u32, 16),
                Some([0, 0, i32::MAX, 4]),
                Some([0, 0]),
                ok([0, 0, i32::MAX, 4], [0, 0]),
            ),
        ];
        for (name, s, d, sr, dp, want) in cases {
            assert_eq!(check_update_surface(s, d, sr, dp), want, "{name}");
        }
    }

    #[test]
    fn lockability() {
        use pool::*;
        assert!(!lockable(Kind::Texture, DEFAULT, 0, f::A8R8G8B8, false));
        assert!(lockable(
            Kind::Texture,
            DEFAULT,
            usage::DYNAMIC,
            f::A8R8G8B8,
            false
        ));
        assert!(lockable(Kind::Texture, MANAGED, 0, f::A8R8G8B8, false));
        assert!(lockable(Kind::Offscreen, DEFAULT, 0, f::A8R8G8B8, false));
        assert!(!lockable(
            Kind::RenderTarget,
            DEFAULT,
            0,
            f::A8R8G8B8,
            false
        ));
        assert!(lockable(Kind::RenderTarget, DEFAULT, 0, f::A8R8G8B8, true));
        assert!(!lockable(Kind::DepthStencil, DEFAULT, 0, f::D24S8, false));
        assert!(lockable(
            Kind::DepthStencil,
            DEFAULT,
            0,
            f::D16_LOCKABLE,
            false
        ));
        // d3d9-tables-o.md OL-T1
        for p in [DEFAULT, MANAGED, SYSTEMMEM, SCRATCH] {
            for via_texture in [true, false] {
                assert_eq!(unlock_unlocked(Kind::Texture, p, via_texture), D3D_OK);
                let cube = if via_texture && p != DEFAULT {
                    D3D_OK
                } else {
                    D3DERR_INVALIDCALL
                };
                assert_eq!(
                    unlock_unlocked(Kind::Cube, p, via_texture),
                    cube,
                    "pool {p} via the cube texture {via_texture}"
                );
                assert_eq!(
                    unlock_unlocked(Kind::Volume, p, via_texture),
                    D3DERR_INVALIDCALL
                );
            }
        }
        for kind in [Kind::Offscreen, Kind::RenderTarget, Kind::DepthStencil] {
            assert_eq!(unlock_unlocked(kind, DEFAULT, false), D3DERR_INVALIDCALL);
        }
        assert_eq!(
            unlock_unlocked(Kind::Offscreen, SYSTEMMEM, false),
            D3DERR_INVALIDCALL
        );
    }

    fn level<'a>(kind: Kind, p: u32, fmt: &'a Format, w: u32, h: u32, d: u32) -> LockLevel<'a> {
        LockLevel {
            kind,
            pool: p,
            fmt,
            width: w,
            height: h,
            depth: d,
            row_pitch: fmt.pitch(w),
            slice_pitch: fmt.pitch(w) * fmt.rows(h),
        }
    }

    fn rect(l: i32, t: i32, r: i32, b: i32) -> Option<[i32; 6]> {
        Some([l, t, 0, r, b, 1])
    }

    /// docs/specs/d3d9-tables.md LK-2 and LK-2a: A8R8G8B8 128x128, every irregular rectangle
    /// accepted with the offset of its left and top in the managed, system-memory and scratch
    /// pools, and in D3DPOOL_DEFAULT (build A's answer, kept until a GPU record decides); the
    /// unlock uploads the part inside the level (LK-4).
    #[test]
    fn lenient_rects_outside_default_pool() {
        let fmt = format::info(f::A8R8G8B8).unwrap();
        let bad = [
            (60, 60, 60, 68),
            (60, 60, 68, 60),
            (68, 60, 60, 68),
            (60, 68, 68, 60),
            (-8, 60, 0, 68),
            (60, -8, 68, 0),
            (-16, 60, -8, 68),
            (60, -16, 68, -8),
            (60, 60, 136, 68),
            (60, 60, 68, 136),
            (136, 60, 144, 68),
            (60, 136, 68, 144),
        ];
        for kind in [Kind::Offscreen, Kind::Texture, Kind::Cube] {
            for p in [pool::SCRATCH, pool::SYSTEMMEM, pool::MANAGED, pool::DEFAULT] {
                let l = level(kind, p, &fmt, 128, 128, 1);
                for (a, b, c, d) in bad {
                    let r = check_lock(&l, rect(a, b, c, d)).unwrap();
                    assert_eq!(r.offset, i64::from(b) * 512 + i64::from(a) * 4);
                }
                let r = check_lock(&l, rect(60, 60, 68, 68)).unwrap();
                assert_eq!(
                    r,
                    Locked {
                        offset: 60 * 512 + 240,
                        region: Some([60, 60, 68, 68])
                    }
                );
            }
        }
        // a rect outside the level uploads nothing of its own: the whole level
        let l = level(Kind::Texture, pool::MANAGED, &fmt, 128, 128, 1);
        assert_eq!(check_lock(&l, rect(136, 60, 144, 68)).unwrap().region, None);
        assert_eq!(
            check_lock(&l, rect(60, 60, 136, 68)).unwrap().region,
            Some([60, 60, 128, 68])
        );
    }

    /// docs/specs/d3d9-tables.md table L-1 (LK-2, LK-2a, LK-3; L-T): every rectangle of the
    /// table on 64 x 64 A8R8G8B8 and DXT1 levels in the managed, system-memory and scratch
    /// pools, and build A's default-pool column for a dynamic texture and an offscreen plain
    /// surface; level 5 of a DXT1 texture; the volume boxes.
    #[test]
    fn table_l1() {
        const IC: Option<i64> = None;
        let argb = format::info(f::A8R8G8B8).unwrap();
        let dxt1 = format::info(f::DXT1).unwrap();
        // rectangle, A8R8G8B8 and DXT1 outside the default pool, then in it (build A)
        let rows: [([i32; 4], [Option<i64>; 4]); 10] = [
            (
                [8, 8, 16, 16],
                [Some(2080), Some(272), Some(2080), Some(272)],
            ),
            ([0, 0, 64, 64], [Some(0), Some(0), Some(0), Some(0)]),
            ([60, 60, 70, 70], [Some(15600), Some(2040), Some(15600), IC]),
            ([70, 70, 80, 80], [Some(18200), Some(2312), Some(18200), IC]),
            ([10, 10, 5, 5], [Some(2600), Some(272), Some(2600), IC]),
            ([8, 8, 8, 8], [Some(2080), Some(272), Some(2080), IC]),
            ([-4, 0, 4, 4], [Some(-16), Some(-8), Some(-16), IC]),
            ([1, 1, 8, 8], [Some(260), Some(0), Some(260), IC]),
            ([0, 0, 6, 6], [Some(0), Some(0), Some(0), IC]),
            (
                [4, 4, 12, 12],
                [Some(1040), Some(136), Some(1040), Some(136)],
            ),
        ];
        let lock = |kind, p, fmt: &Format, w, h, r: [i32; 4]| {
            check_lock(&level(kind, p, fmt, w, h, 1), rect(r[0], r[1], r[2], r[3]))
                .map(|l| l.offset)
                .map_err(|e| assert_eq!(e, D3DERR_INVALIDCALL))
                .ok()
        };
        for (r, want) in rows {
            for p in [pool::MANAGED, pool::SYSTEMMEM, pool::SCRATCH] {
                for kind in [Kind::Texture, Kind::Offscreen] {
                    assert_eq!(lock(kind, p, &argb, 64, 64, r), want[0], "{r:?} pool {p}");
                    assert_eq!(lock(kind, p, &dxt1, 64, 64, r), want[1], "{r:?} pool {p}");
                }
            }
            for kind in [Kind::Texture, Kind::Offscreen] {
                assert_eq!(
                    lock(kind, pool::DEFAULT, &argb, 64, 64, r),
                    want[2],
                    "{r:?}"
                );
                assert_eq!(
                    lock(kind, pool::DEFAULT, &dxt1, 64, 64, r),
                    want[3],
                    "{r:?}"
                );
            }
        }
        // LK-2's offsets round down: a left or top short of the block grid is the block before it
        assert_eq!(
            lock(Kind::Texture, pool::MANAGED, &dxt1, 64, 64, [-1, 0, 4, 4]),
            Some(-8)
        );
        assert_eq!(
            lock(Kind::Texture, pool::MANAGED, &dxt1, 64, 64, [0, -1, 4, 4]),
            Some(-128)
        );
        // level 5 (2 x 2, pitch 8) of a managed 64 x 64 DXT1 texture
        assert_eq!(dxt1.pitch(2), 8);
        for (r, want) in [
            ([8, 8, 16, 16], 32),
            ([60, 60, 70, 70], 240),
            ([4, 4, 12, 12], 16),
        ] {
            assert_eq!(
                lock(Kind::Texture, pool::MANAGED, &dxt1, 2, 2, r),
                Some(want)
            );
        }
        // a 16 x 16 x 16 A8R8G8B8 volume: row pitch 64, slice pitch 1024
        for p in [pool::MANAGED, pool::SYSTEMMEM, pool::SCRATCH] {
            let l = level(Kind::Volume, p, &argb, 16, 16, 16);
            assert_eq!((l.row_pitch, l.slice_pitch), (64, 1024));
            assert_eq!(
                check_lock(&l, Some([4, 4, 4, 8, 8, 8])).unwrap().offset,
                4368
            );
            for b in [
                [12, 12, 12, 20, 20, 20],
                [8, 8, 8, 4, 4, 4],
                [4, 4, 4, 4, 4, 4],
                [4, 4, 4, 8, 8, 4],
            ] {
                assert_eq!(check_lock(&l, Some(b)), Err(D3DERR_INVALIDCALL), "{b:?}");
            }
        }
    }

    /// docs/specs/d3d9-tables.md LK-2 and LK-2a: DXTn rectangles off the 4 x 4 grid and empty
    /// ones fail only in D3DPOOL_DEFAULT; whole blocks, and blocks ending at the level's edge,
    /// lock everywhere.
    #[test]
    fn block_rects() {
        for fmt in [f::DXT1, f::DXT3, f::DXT5] {
            let info = format::info(fmt).unwrap();
            for (p, lenient) in [
                (pool::DEFAULT, false),
                (pool::SCRATCH, true),
                (pool::SYSTEMMEM, true),
                (pool::MANAGED, true),
            ] {
                let l = level(Kind::Texture, p, &info, 128, 128, 1);
                for r in [
                    rect(2, 0, 4, 4),
                    rect(0, 0, 2, 4),
                    rect(0, 2, 4, 4),
                    rect(0, 0, 4, 2),
                    rect(60, 60, 60, 68),
                ] {
                    assert_eq!(
                        check_lock(&l, r).is_ok(),
                        lenient,
                        "{fmt:#x} pool {p} {r:?}"
                    );
                }
                assert!(check_lock(&l, rect(0, 0, 4, 4)).is_ok());
                // the level's edge ends a block
                let l = level(Kind::Texture, p, &info, 6, 6, 1);
                assert!(check_lock(&l, rect(4, 4, 6, 6)).is_ok());
            }
        }
    }

    /// docs/specs/d3d9-tables.md LK-3: offsets of 24x8x8 scratch volumes (front x slice pitch,
    /// plus rows of blocks x row pitch, plus blocks x block bytes); empty and past-the-edge
    /// boxes fail, and so do boxes off the block grid (LK-3a).
    #[test]
    fn volume_boxes() {
        for (fmt, bw, bh, bytes) in [
            (f::DXT1, 4, 4, 8),
            (f::DXT5, 4, 4, 16),
            (f::YUY2, 2, 1, 4),
            (f::UYVY, 2, 1, 4),
        ] {
            let info = format::info(fmt).unwrap();
            let l = level(Kind::Volume, pool::SCRATCH, &info, 24, 8, 8);
            let row = 24 / bw * bytes;
            let slice = 8 / bh * row;
            assert_eq!((l.row_pitch as i64, l.slice_pitch as i64), (row, slice));
            for (x, y, z) in [
                (0, 0, 0),
                (0, 0, 3),
                (0, 4, 0),
                (0, 4, 3),
                (4, 0, 0),
                (4, 0, 3),
                (4, 4, 0),
                (4, 4, 3),
            ] {
                let r = check_lock(&l, Some([x, y, z, 8, 8, 8])).unwrap();
                let expect =
                    i64::from(z) * slice + i64::from(y) / bh * row + i64::from(x) / bw * bytes;
                assert_eq!(r.offset, expect, "{fmt:#x} {x}x{y}x{z}");
            }
            let half_w = (bw / 2) as i32;
            let (bwi, bhi) = (bw as i32, bh as i32);
            assert!(check_lock(&l, Some([half_w, 0, 0, bwi, bhi, 1])).is_err());
            assert!(check_lock(&l, Some([0, 0, 0, half_w, bhi, 1])).is_err());
            if bh > 1 {
                assert!(check_lock(&l, Some([0, bhi / 2, 0, bwi, bhi, 1])).is_err());
            }
            assert!(check_lock(&l, Some([0, 0, 0, bwi, bhi, 1])).is_ok());
            // volumes never take bad boxes
            assert!(check_lock(&l, Some([0, 0, 3, 8, 8, 9])).is_err());
            assert!(check_lock(&l, Some([0, 0, 3, 8, 8, 3])).is_err());
        }
    }

    /// 3Dc with VMMATE_D3D9_CAPS: ATI1N / ATI2N are offered as the executor's BC4 / BC5 for 2D
    /// and cube textures and surfaces, never volumes (docs/specs/d3d9-tables.md AT-1, AT-2);
    /// without the caps they are not offered and no pool creates them (AT-3).
    #[test]
    fn ati_formats_with_caps() {
        use rtype::*;
        const FOURCC_ATI1: u32 = u32::from_le_bytes(*b"ATI1");
        for (fmt, host, bytes) in [(FOURCC_ATI1, 80, 8), (FOURCC_ATI2, 83, 16)] {
            assert_eq!(
                format::info_ext(fmt, crate::format::Ext::ati(false)),
                format::info(fmt)
            );
            let off = format::info(fmt).unwrap();
            let on = format::info_ext(fmt, crate::format::Ext::ati(true)).unwrap();
            assert!(off.cpu_only && !off.broken_pitch());
            assert_eq!(
                (
                    on.host,
                    on.block,
                    on.block_bytes,
                    on.host_bytes,
                    on.cpu_only
                ),
                (host, 4, bytes, bytes, false)
            );
            assert!(on.broken_pitch() && on.is_compressed() && !on.verify_size);
            for t in [SURFACE, TEXTURE, CUBETEXTURE] {
                assert_eq!(
                    check_device_format_ext(0, t, fmt, crate::format::Ext::ati(true)),
                    Ok(Support::Yes)
                );
                // d3d9-tables-o.md OF-T8 (OF-2b (3)): DYNAMIC on SURFACE is an invalid call
                let dynamic = if t == SURFACE {
                    Err(D3DERR_INVALIDCALL)
                } else {
                    Ok(Support::Yes)
                };
                assert_eq!(
                    check_device_format_ext(usage::DYNAMIC, t, fmt, crate::format::Ext::ati(true)),
                    dynamic
                );
                assert_eq!(check_device_format(0, t, fmt), Err(D3DERR_NOTAVAILABLE));
                for u in [
                    usage::RENDERTARGET,
                    usage::DEPTHSTENCIL,
                    usage::QUERY_SRGBREAD,
                ] {
                    assert!(
                        check_device_format_ext(u, t, fmt, crate::format::Ext::ati(true)).is_err()
                    );
                }
            }
            assert_eq!(
                check_device_format_ext(
                    usage::AUTOGENMIPMAP,
                    TEXTURE,
                    fmt,
                    crate::format::Ext::ati(true)
                ),
                Ok(Support::NoAutogen)
            );
            for t in [VOLUME, VOLUMETEXTURE] {
                assert!(check_device_format_ext(0, t, fmt, crate::format::Ext::ati(true)).is_err());
            }
            // d3d9-tables-o.md OF-8, OC-5b: extension formats from 4x4 up, not block-checked
            let make = |kind, p, w, h| {
                check_create_ext(
                    &CreateDesc {
                        kind,
                        format: fmt,
                        pool: p,
                        usage: 0,
                        width: w,
                        height: h,
                        depth: 1,
                        levels: 1,
                        ex: false,
                    },
                    crate::format::Ext::ati(true),
                )
            };
            for (w, h) in [(4, 4), (8, 4), (5, 6), (7, 8), (4, 7)] {
                for p in [pool::DEFAULT, pool::MANAGED, pool::SYSTEMMEM, pool::SCRATCH] {
                    assert_eq!(make(Kind::Texture, p, w, h), Ok(()), "{fmt:#x} {p} {w}x{h}");
                    if p != pool::MANAGED {
                        assert_eq!(make(Kind::Offscreen, p, w, h), Ok(()));
                    }
                }
                assert_eq!(make(Kind::Cube, pool::MANAGED, w, w), Ok(()));
            }
            assert_eq!(
                make(Kind::Volume, pool::MANAGED, 4, 4),
                Err(D3DERR_INVALIDCALL)
            );
            assert_eq!(make(Kind::Volume, pool::SCRATCH, 4, 4), Ok(()));
            assert_eq!(
                create(Kind::Texture, fmt, pool::MANAGED, 0, 4, 4),
                Err(D3DERR_INVALIDCALL)
            );
            assert_eq!(
                make(Kind::RenderTarget, pool::DEFAULT, 4, 4),
                Err(D3DERR_INVALIDCALL)
            );
        }
    }

    /// docs/specs/d3d9-tables.md AT-2: with VMMATE_D3D9_CAPS a 128x128 ATI1N / ATI2N scratch
    /// surface or managed texture reports a pitch of one byte per texel (128) and offsets per
    /// texel with no grid ((60, 60) gives 7740, (1, 1) 129); the memory keeps the block layout
    /// and holds at least pitch x height bytes. AT-3: without the switch the formats are not
    /// offered and neither pool creates them. ATI2N's views: d3d9-tables-o.md OF-10.
    #[test]
    fn ati_broken_pitch_and_swizzle() {
        use vmmate_gpucmd::cmd::swizzle::*;
        const FOURCC_ATI1: u32 = u32::from_le_bytes(*b"ATI1");
        for (fmt, bytes) in [(FOURCC_ATI1, 8u32), (FOURCC_ATI2, 16)] {
            let info = format::info_ext(fmt, crate::format::Ext::ati(true)).unwrap();
            assert_eq!(info.lock_pitch(128), 128);
            assert_eq!(info.pitch(128), 32 * bytes);
            assert_eq!(info.lock_pitch(6), 6);
            for (kind, p) in [
                (Kind::Offscreen, pool::SCRATCH),
                (Kind::Texture, pool::MANAGED),
            ] {
                let made = check_create_ext(
                    &CreateDesc {
                        kind,
                        format: fmt,
                        pool: p,
                        usage: 0,
                        width: 128,
                        height: 128,
                        depth: 1,
                        levels: 1,
                        ex: false,
                    },
                    crate::format::Ext::ati(true),
                );
                assert_eq!(made, Ok(()));
                let l = LockLevel {
                    row_pitch: info.lock_pitch(128),
                    slice_pitch: info.lock_pitch(128) * 128,
                    ..level(kind, p, &info, 128, 128, 1)
                };
                let r = check_lock(&l, rect(60, 60, 68, 68)).unwrap();
                assert_eq!(r.offset, 7740);
                assert_eq!(r.region, Some([60, 60, 68, 68]));
                assert_eq!(check_lock(&l, rect(1, 1, 8, 8)).unwrap().offset, 129);
                assert_eq!(check_lock(&l, None).unwrap().offset, 0);
            }
            // the block layout is 32 x 32 blocks; the copy holds pitch * height bytes too
            assert_eq!(info.surface_bytes(128, 128), (32 * 32 * bytes) as usize);
            assert_eq!(
                info.level_bytes(128, 128),
                (32 * 32 * bytes).max(128 * 128) as usize
            );
            assert_eq!(info.level_bytes(4, 4), (bytes as usize).max(16));
            assert_eq!(info.level_bytes(8, 4), (2 * bytes as usize).max(32));
            assert_eq!(info.level_bytes(1, 1), bytes as usize);
            assert_eq!(info.level_bytes(16384, 16384), 16384 * 16384);
            // without the caps (AT-3): not offered, and no pool creates them, scratch included
            let off = format::info(fmt).unwrap();
            assert!(!off.broken_pitch());
            assert_eq!(off.view_swizzle(), IDENTITY);
            assert_eq!(
                check_device_format(0, rtype::SURFACE, fmt),
                Err(D3DERR_NOTAVAILABLE)
            );
            for p in [pool::SCRATCH, pool::MANAGED, pool::SYSTEMMEM, pool::DEFAULT] {
                assert_eq!(
                    create(Kind::Offscreen, fmt, p, 0, 128, 128),
                    Err(D3DERR_INVALIDCALL)
                );
                assert_eq!(
                    create(Kind::Texture, fmt, p, 0, 128, 128),
                    Err(D3DERR_INVALIDCALL)
                );
            }
        }
        let ati1 = format::info_ext(FOURCC_ATI1, crate::format::Ext::ati(true)).unwrap();
        let ati2 = format::info_ext(FOURCC_ATI2, crate::format::Ext::ati(true)).unwrap();
        assert_eq!(ati1.view_swizzle(), IDENTITY);
        assert_eq!(ati2.view_swizzle(), [GREEN, RED, ONE, ONE]);
        // every other format: identity views, block pitches
        for d in 0..=200u32 {
            if let Some(i) = format::info(d) {
                assert_eq!(i.view_swizzle(), IDENTITY, "{d}");
                assert!(!i.broken_pitch(), "{d}");
                assert_eq!(
                    format::info_ext(d, crate::format::Ext::ati(true)),
                    Some(i),
                    "{d}"
                );
            }
        }
        for d in [f::DXT1, f::DXT5, f::YUY2, f::INTZ] {
            assert_eq!(
                format::info_ext(d, crate::format::Ext::ati(true)),
                format::info(d)
            );
        }
    }
}
