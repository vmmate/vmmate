//! D3DFORMAT -> the executor's (DXGI) formats, plus the CPU conversions for D3D9 formats
//! the executor has no direct equivalent for.
//!
//! Every D3D9 resource keeps its D3D9 layout on the CPU side (what `LockRect` exposes:
//! pitch, blocks, 16-bit packing); [`Format::host`] is what the executor stores. When the
//! two differ ([`Conv`] is not `None`), uploads go through [`convert`]: 16/24-bit packed
//! colour, luminance and alpha formats expand to BGRA8, palettized formats expand through
//! the device's palette, and DXT1-5 are decoded to BGRA8 (phase 1; Apple GPUs sample BC
//! natively, the executor gains BC formats in phase 2 and DXT then uploads as is).

/// D3DFORMAT values (`D3DFMT_*`).
pub mod d3dfmt {
    pub const UNKNOWN: u32 = 0;
    pub const R8G8B8: u32 = 20;
    pub const A8R8G8B8: u32 = 21;
    pub const X8R8G8B8: u32 = 22;
    pub const R5G6B5: u32 = 23;
    pub const X1R5G5B5: u32 = 24;
    pub const A1R5G5B5: u32 = 25;
    pub const A4R4G4B4: u32 = 26;
    pub const R3G3B2: u32 = 27;
    pub const A8: u32 = 28;
    pub const A8R3G3B2: u32 = 29;
    pub const X4R4G4B4: u32 = 30;
    pub const A2B10G10R10: u32 = 31;
    pub const A8B8G8R8: u32 = 32;
    pub const X8B8G8R8: u32 = 33;
    pub const G16R16: u32 = 34;
    pub const A2R10G10B10: u32 = 35;
    pub const A16B16G16R16: u32 = 36;
    pub const A8P8: u32 = 40;
    pub const P8: u32 = 41;
    pub const L8: u32 = 50;
    pub const A8L8: u32 = 51;
    pub const A4L4: u32 = 52;
    pub const V8U8: u32 = 60;
    pub const L6V5U5: u32 = 61;
    pub const X8L8V8U8: u32 = 62;
    pub const Q8W8V8U8: u32 = 63;
    pub const V16U16: u32 = 64;
    pub const A2W10V10U10: u32 = 67;
    pub const D16_LOCKABLE: u32 = 70;
    pub const D32: u32 = 71;
    pub const D15S1: u32 = 73;
    pub const D24S8: u32 = 75;
    pub const D24X8: u32 = 77;
    pub const D24X4S4: u32 = 79;
    pub const D16: u32 = 80;
    pub const L16: u32 = 81;
    pub const D32F_LOCKABLE: u32 = 82;
    pub const D24FS8: u32 = 83;
    pub const D32_LOCKABLE: u32 = 84;
    pub const S8_LOCKABLE: u32 = 85;
    pub const VERTEXDATA: u32 = 100;
    pub const INDEX16: u32 = 101;
    pub const INDEX32: u32 = 102;
    pub const Q16W16V16U16: u32 = 110;
    pub const R16F: u32 = 111;
    pub const G16R16F: u32 = 112;
    pub const A16B16G16R16F: u32 = 113;
    pub const R32F: u32 = 114;
    pub const G32R32F: u32 = 115;
    pub const A32B32G32R32F: u32 = 116;
    pub const CXV8U8: u32 = 117;
    pub const A1: u32 = 118;
    pub const A2B10G10R10_XR_BIAS: u32 = 119;
    pub const BINARYBUFFER: u32 = 199;
    pub const fn fourcc(s: &[u8; 4]) -> u32 {
        u32::from_le_bytes(*s)
    }
    pub const DXT1: u32 = fourcc(b"DXT1");
    pub const DXT2: u32 = fourcc(b"DXT2");
    pub const DXT3: u32 = fourcc(b"DXT3");
    pub const DXT4: u32 = fourcc(b"DXT4");
    pub const DXT5: u32 = fourcc(b"DXT5");
    pub const INTZ: u32 = fourcc(b"INTZ");
    pub const YUY2: u32 = fourcc(b"YUY2");
    pub const UYVY: u32 = fourcc(b"UYVY");
    pub const ATI1: u32 = fourcc(b"ATI1");
    pub const ATI2: u32 = fourcc(b"ATI2");
    pub const NULL: u32 = fourcc(b"NULL");
    pub const G8R8_G8B8: u32 = fourcc(b"GRGB");
    pub const R8G8_B8G8: u32 = fourcc(b"RGBG");
    pub const MULTI2_ARGB8: u32 = fourcc(b"MET1");
    /// Depth textures read back raw (no comparison): DF16, DF24 and INTZ above
    /// (d3d9-tables-o.md OF-11).
    pub const DF16: u32 = fourcc(b"DF16");
    pub const DF24: u32 = fourcc(b"DF24");
    /// RESZ (d3d9-tables.md MS-12): `D3DRS_POINTSIZE =` [`crate::msaa::RESZ_CODE`] resolves the
    /// depth surface into the texture at sampler 0.
    pub const RESZ: u32 = fourcc(b"RESZ");
}

/// DXGI formats used here.
pub mod dxgi {
    pub const R32G32B32A32_FLOAT: u32 = 2;
    pub const R32G32_FLOAT: u32 = 16;
    pub const R16G16B16A16_FLOAT: u32 = 10;
    pub const R16G16B16A16_UNORM: u32 = 11;
    pub const R10G10B10A2_UNORM: u32 = 24;
    pub const R8G8B8A8_UNORM: u32 = 28;
    pub const R8G8B8A8_SNORM: u32 = 31;
    pub const R16G16B16A16_SNORM: u32 = 13;
    pub const R16G16_FLOAT: u32 = 34;
    pub const R16G16_UNORM: u32 = 35;
    pub const D32_FLOAT: u32 = 40;
    pub const R32_FLOAT: u32 = 41;
    pub const D24_UNORM_S8_UINT: u32 = 45;
    pub const R16_FLOAT: u32 = 54;
    pub const D16_UNORM: u32 = 55;
    pub const R16_UINT: u32 = 57;
    pub const R32_UINT: u32 = 42;
    pub const B8G8R8A8_UNORM: u32 = 87;
    pub const B8G8R8X8_UNORM: u32 = 88;
    pub const A8_UNORM: u32 = 65;
    pub const B5G6R5_UNORM: u32 = 85;
    pub const B5G5R5A1_UNORM: u32 = 86;
    pub const B4G4R4A4_UNORM: u32 = 115;
}

/// How D3D9 bytes become executor bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Conv {
    /// Same layout.
    None,
    /// R8G8B8A8 with alpha forced to 1 (X8B8G8R8).
    ForceAlphaRgba8,
    R8G8B8,
    R5G6B5,
    X1R5G5B5,
    A1R5G5B5,
    A4R4G4B4,
    X4R4G4B4,
    R3G3B2,
    A8R3G3B2,
    A8,
    L8,
    A8L8,
    A4L4,
    /// L16 -> R16G16B16A16_UNORM (l, l, l, 1).
    L16,
    /// A2R10G10B10 -> R10G10B10A2 (swap red and blue).
    A2R10G10B10,
    /// V8U8 -> R8G8B8A8_SNORM (u, v, 1, 1).
    V8U8,
    /// X8L8V8U8 -> R16G16B16A16_SNORM (u / 127, v / 127, l / 255, 1; d3d9-tables-o.md OF-7).
    X8L8V8U8,
    P8,
    A8P8,
    Dxt1,
    /// DXT2 and DXT3 (DXT2 is premultiplied; decoded the same, as D3D9 samples it).
    Dxt3,
    /// DXT4 and DXT5.
    Dxt5,
}

/// Channels D3D9 reads as 1.0 from a texture of format `f` that has no such channel
/// (bit 0: blue, bit 1: green): one- and two-channel float and 16-bit formats sample as
/// (r, 1, 1, 1) and (r, g, 1, 1) where D3D10+ reads 0 (d3d9-tables-o.md OF-9).
pub fn one_filled(f: u32) -> u8 {
    match f {
        d3dfmt::R16F | d3dfmt::R32F => 0b11,
        d3dfmt::G16R16 | d3dfmt::G16R16F | d3dfmt::G32R32F => 0b01,
        _ => 0,
    }
}

/// One D3D9 format's layout and executor mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub d3d: u32,
    /// Executor (DXGI) format.
    pub host: u32,
    pub conv: Conv,
    /// Executor block size in texels (1, or 4 for BC) and D3D9 bytes per block (or per
    /// texel).
    pub block: u32,
    pub block_bytes: u32,
    /// D3D9 block size in texels (what `LockRect` pitches and offsets count): 4x4 for DXTn,
    /// 2x1 for the packed 4:2:2 formats (YUY2, UYVY), 1x1 otherwise.
    pub block_w: u32,
    pub block_h: u32,
    /// Resource sizes must be whole blocks (DXTn; the 4:2:2 formats are not checked).
    pub verify_size: bool,
    /// Known to the runtime but without an executor format: only CPU pools hold it
    /// (`D3DPOOL_SCRATCH` resources of every format the runtime knows), and
    /// `CheckDeviceFormat` reports it unsupported.
    pub cpu_only: bool,
    /// Bytes per texel of the executor format.
    pub host_bytes: u32,
    pub depth: bool,
    pub stencil: bool,
    /// Usable as a render target (the GPU writes the host format directly).
    pub render_target: bool,
}

impl Format {
    /// D3D9 row pitch of `width` texels (one row of blocks for DXT), rounded up to 4
    /// bytes as D3D9 runtimes lay surfaces out (apps depend on the exact value: a 5-texel
    /// R5G6B5 row is 12 bytes; d3d9-tables-o.md OM-1).
    pub fn pitch(&self, width: u32) -> u32 {
        self.row_bytes(width).saturating_add(3) & !3
    }

    /// Bytes of texel data in one row of `width` texels (the pitch without its padding).
    pub fn row_bytes(&self, width: u32) -> u32 {
        width
            .div_ceil(self.block_w)
            .max(1)
            .saturating_mul(self.block_bytes)
    }

    /// Rows of the D3D9 layout for `height` texels (rows of blocks for DXT).
    pub fn rows(&self, height: u32) -> u32 {
        height.div_ceil(self.block_h).max(1)
    }

    /// Bytes of one D3D9 surface (saturating: 16384 x 16384 x 16 bytes is 4 GiB, more than a
    /// 32-bit usize; `create_image` refuses images whose [`Format::image_bytes`] passes
    /// `isize::MAX`).
    pub fn surface_bytes(&self, width: u32, height: u32) -> usize {
        usize::try_from(u64::from(self.pitch(width)) * u64::from(self.rows(height)))
            .unwrap_or(usize::MAX)
    }

    /// Executor row pitch of `width` texels.
    pub fn host_pitch(&self, width: u32) -> u32 {
        width.max(1).saturating_mul(self.host_bytes)
    }

    /// Bytes of a whole image of `faces` faces of `levels` levels (`depth` slices at level 0):
    /// the larger of its D3D9 layout and its executor layout (what a readback holds), in u64 so
    /// it cannot wrap. Every size the device computes for the image's CPU copy and readbacks is
    /// at most this.
    pub fn image_bytes(&self, width: u32, height: u32, depth: u32, levels: u32, faces: u32) -> u64 {
        let mut cpu = 0u64;
        let mut host = 0u64;
        for l in 0..levels.min(32) {
            let (w, h, d) = (
                (width >> l).max(1),
                (height >> l).max(1),
                u64::from((depth >> l).max(1)),
            );
            cpu = cpu.saturating_add(
                (u64::from(self.pitch(w)) * u64::from(self.rows(h))).saturating_mul(d),
            );
            host = host
                .saturating_add((u64::from(self.host_pitch(w)) * u64::from(h)).saturating_mul(d));
        }
        cpu.max(host).saturating_mul(u64::from(faces))
    }

    pub fn is_compressed(&self) -> bool {
        self.block > 1
    }

    /// Lock rectangles are counted in blocks (DXTn, YUY2/UYVY).
    pub fn has_blocks(&self) -> bool {
        self.block_w > 1 || self.block_h > 1
    }

    /// Whether LockRect reports this block format per texel instead of per block: one byte per
    /// texel for the pitch and the offsets, with no block grid, while the memory keeps the block
    /// layout (docs/specs/d3d9-tables.md AT-2). Only ATI1N and ATI2N while they are offered
    /// (`VMMATE_D3D9_CAPS=1`, the executor's BC4 / BC5 rows); without the switch they are not
    /// offered and no resource of theirs exists (AT-3, AT-4). AT-2 is NEEDS-SOURCE (build A's
    /// `-caps` record; only a Windows record on a GPU whose driver offers the formats decides), so
    /// this is the one place that answer lives: `lock_pitch`, `level_bytes` and `check_lock` read it.
    pub fn broken_pitch(&self) -> bool {
        // AT-2, AT-3: the ATI1N / ATI2N rows are executor formats (not CPU-only) only when
        // VMMATE_D3D9_CAPS=1 offers them ([`info_ext`]); [`info`]'s rows never pitch per texel
        matches!(self.d3d, d3dfmt::ATI1 | d3dfmt::ATI2) && !self.cpu_only
    }

    /// The row pitch LockRect reports for a level `width` texels wide: the D3D9 layout's pitch,
    /// one row of blocks for block formats (docs/specs/d3d9-tables.md LK-1), or one byte per
    /// texel for [`Format::broken_pitch`] formats (AT-2).
    pub fn lock_pitch(&self, width: u32) -> u32 {
        // AT-2 says nothing about a width of 0. Our choice: count it as 1, as `pitch` and
        // `level_bytes` already do, so the reported pitch is never 0 and stays within the
        // `level_bytes` the level's copy holds.
        if self.broken_pitch() {
            return width.max(1);
        }
        // LK-1a: the row pitch of the level's own layout, one row of blocks for block formats
        self.pitch(width)
    }

    /// Bytes of the CPU copy of one level: its D3D9 layout and, for broken-pitch formats, at
    /// least the `lock_pitch * height` bytes an app may write through the reported pitch.
    pub fn level_bytes(&self, width: u32, height: u32) -> usize {
        let bytes = self.surface_bytes(width, height);
        if self.broken_pitch() {
            bytes.max((width.max(1) as usize).saturating_mul(height.max(1) as usize))
        } else {
            bytes
        }
    }

    /// The channels a shader reads through the texture's view, per output component (red,
    /// green, blue, alpha) one of [`vmmate_gpucmd::cmd::swizzle`]: d3d9-tables-o.md OF-10
    /// (NEEDS-SOURCE, retained). ATI2N while it is offered (`VMMATE_D3D9_CAPS`): red is the
    /// value of the block's second 8-byte half and green the value of its first half, that is
    /// the two channels of the executor's BC5 exchanged; blue and alpha read 1. ATI1N needs no
    /// mapping: the executor's BC4 already reads (the block's value, 0, 0, 1). Every other
    /// format: the identity.
    pub fn view_swizzle(&self) -> [u8; 4] {
        use vmmate_gpucmd::cmd::swizzle::*;
        match (self.d3d, self.host) {
            (d3dfmt::ATI2, _) if !self.cpu_only => [GREEN, RED, ONE, ONE],
            // the [`native`] rows: X channels read 1
            (d3dfmt::X1R5G5B5, dxgi::B5G5R5A1_UNORM) | (d3dfmt::X4R4G4B4, dxgi::B4G4R4A4_UNORM) => {
                [RED, GREEN, BLUE, ONE]
            }
            _ => IDENTITY,
        }
    }

    /// The D3D9 format has an X channel (X8R8G8B8, X1R5G5B5, X4R4G4B4, X8B8G8R8), or is
    /// stored in the executor's X8 format: alpha reads 1, a render target of it never writes
    /// alpha (its clears write 1), and the executor need not keep the bits.
    pub fn x_alpha(&self) -> bool {
        self.host == dxgi::B8G8R8X8_UNORM
            || matches!(
                self.d3d,
                d3dfmt::X8R8G8B8 | d3dfmt::X1R5G5B5 | d3dfmt::X4R4G4B4 | d3dfmt::X8B8G8R8
            )
    }
}

const fn f(d3d: u32, host: u32, conv: Conv, block_bytes: u32, host_bytes: u32) -> Format {
    Format {
        d3d,
        host,
        conv,
        block: 1,
        block_bytes,
        host_bytes,
        block_w: 1,
        block_h: 1,
        verify_size: false,
        cpu_only: false,
        depth: false,
        stencil: false,
        render_target: false,
    }
}

const fn rt(mut x: Format) -> Format {
    x.render_target = true;
    x
}

/// A DXT format decoded to BGRA8 on the CPU (for executors without BC formats).
const fn dxt(d3d: u32, conv: Conv, block_bytes: u32) -> Format {
    Format {
        d3d,
        host: dxgi::B8G8R8A8_UNORM,
        conv,
        block: 4,
        block_bytes,
        host_bytes: 4,
        block_w: 4,
        block_h: 4,
        verify_size: true,
        cpu_only: false,
        depth: false,
        stencil: false,
        render_target: false,
    }
}

/// A DXT format uploaded as is: the executor's BC1-3 (Apple GPUs sample them natively).
const fn bc(d3d: u32, host: u32, block_bytes: u32) -> Format {
    Format {
        d3d,
        host,
        conv: Conv::None,
        block: 4,
        block_bytes,
        host_bytes: block_bytes,
        block_w: 4,
        block_h: 4,
        verify_size: true,
        cpu_only: false,
        depth: false,
        stencil: false,
        render_target: false,
    }
}

const fn ds(d3d: u32, host: u32, bytes: u32, stencil: bool) -> Format {
    Format {
        d3d,
        host,
        conv: Conv::None,
        block: 1,
        block_bytes: bytes,
        host_bytes: bytes,
        block_w: 1,
        block_h: 1,
        verify_size: false,
        cpu_only: false,
        depth: true,
        stencil,
        render_target: false,
    }
}

/// ATI1N / ATI2N (3Dc) without VMMATE_D3D9_CAPS: 4x4 blocks of 8 / 16 bytes, sizes not
/// block-checked. Not offered, as by a driver without them: `CheckDeviceFormat` answers
/// D3DERR_NOTAVAILABLE and `resource::check_create` refuses them in every pool, scratch
/// included (docs/specs/d3d9-tables.md AT-3).
const fn ati(d3d: u32, block_bytes: u32) -> Format {
    Format {
        d3d,
        host: dxgi::B8G8R8A8_UNORM,
        conv: Conv::None,
        block: 1,
        block_bytes,
        host_bytes: 4,
        block_w: 4,
        block_h: 4,
        verify_size: false,
        cpu_only: true,
        depth: false,
        stencil: false,
        render_target: false,
    }
}

/// ATI1N / ATI2N with VMMATE_D3D9_CAPS: the app's blocks go to the executor's BC4 / BC5 as
/// they are (every Apple GPU samples BC in hardware); [`Format::broken_pitch`] and
/// [`Format::view_swizzle`] give D3D9's lock layout and channel order. Sizes are not
/// block-checked (as without the caps).
const fn ati_bc(d3d: u32, host: u32, block_bytes: u32) -> Format {
    Format {
        d3d,
        host,
        conv: Conv::None,
        block: 4,
        block_bytes,
        host_bytes: block_bytes,
        block_w: 4,
        block_h: 4,
        verify_size: false,
        cpu_only: false,
        depth: false,
        stencil: false,
        render_target: false,
    }
}

/// A packed 4:2:2 format (YUY2, UYVY): 2x1 blocks of 4 bytes, sizes not block-checked.
/// No executor format yet, so it lives in CPU pools only.
const fn yuv(d3d: u32) -> Format {
    Format {
        d3d,
        host: dxgi::B8G8R8A8_UNORM,
        conv: Conv::None,
        block: 1,
        block_bytes: 4,
        host_bytes: 4,
        block_w: 2,
        block_h: 1,
        verify_size: false,
        cpu_only: true,
        depth: false,
        stencil: false,
        render_target: false,
    }
}

/// A D3DFORMAT member outside table O-1 (d3d9-tables-o.md OC-4a): created in the scratch pool
/// only, with OM-1a's bytes per `block_w` texels. No executor format.
const fn scratch_only(d3d: u32, block_bytes: u32, block_w: u32) -> Format {
    Format {
        d3d,
        host: dxgi::B8G8R8A8_UNORM,
        conv: Conv::None,
        block: 1,
        block_bytes,
        host_bytes: 4,
        block_w,
        block_h: 1,
        verify_size: false,
        cpu_only: true,
        depth: false,
        stencil: false,
        render_target: false,
    }
}

/// The CPU-decoded variant of a DXT format (BGRA8 host format), for executors without BC.
pub fn decoded_dxt(d3d: u32) -> Option<Format> {
    use d3dfmt as d;
    Some(match d3d {
        d::DXT1 => dxt(d3d, Conv::Dxt1, 8),
        d::DXT2 | d::DXT3 => dxt(d3d, Conv::Dxt3, 16),
        d::DXT4 | d::DXT5 => dxt(d3d, Conv::Dxt5, 16),
        _ => return None,
    })
}

/// The format table (every D3D9 format VMMate creates resources in).
pub fn info(d3d: u32) -> Option<Format> {
    use Conv as C;
    use d3dfmt as d;
    use dxgi as x;
    Some(match d3d {
        d::A8R8G8B8 => rt(f(d3d, x::B8G8R8A8_UNORM, C::None, 4, 4)),
        // 'NULL': a render target without memory (depth-only passes, shadow maps); the
        // device binds no colour attachment for it
        d::NULL => rt(f(d3d, x::B8G8R8A8_UNORM, C::None, 4, 4)),
        d::X8R8G8B8 => rt(f(d3d, x::B8G8R8X8_UNORM, C::None, 4, 4)),
        d::A8B8G8R8 => rt(f(d3d, x::R8G8B8A8_UNORM, C::None, 4, 4)),
        d::X8B8G8R8 => f(d3d, x::R8G8B8A8_UNORM, C::ForceAlphaRgba8, 4, 4),
        // the conversions of the rows below write alpha 1, so their host is BGRA8, read
        // without the X8 swizzle
        d::R8G8B8 => f(d3d, x::B8G8R8A8_UNORM, C::R8G8B8, 3, 4),
        d::R5G6B5 => f(d3d, x::B8G8R8X8_UNORM, C::R5G6B5, 2, 4),
        d::X1R5G5B5 => f(d3d, x::B8G8R8X8_UNORM, C::X1R5G5B5, 2, 4),
        d::A1R5G5B5 => f(d3d, x::B8G8R8A8_UNORM, C::A1R5G5B5, 2, 4),
        d::A4R4G4B4 => f(d3d, x::B8G8R8A8_UNORM, C::A4R4G4B4, 2, 4),
        d::X4R4G4B4 => f(d3d, x::B8G8R8A8_UNORM, C::X4R4G4B4, 2, 4),
        d::R3G3B2 => f(d3d, x::B8G8R8A8_UNORM, C::R3G3B2, 1, 4),
        d::A8R3G3B2 => f(d3d, x::B8G8R8A8_UNORM, C::A8R3G3B2, 2, 4),
        d::A8 => f(d3d, x::B8G8R8A8_UNORM, C::A8, 1, 4),
        d::L8 => f(d3d, x::B8G8R8A8_UNORM, C::L8, 1, 4),
        d::A8L8 => f(d3d, x::B8G8R8A8_UNORM, C::A8L8, 2, 4),
        d::A4L4 => f(d3d, x::B8G8R8A8_UNORM, C::A4L4, 1, 4),
        d::L16 => f(d3d, x::R16G16B16A16_UNORM, C::L16, 2, 8),
        d::P8 => f(d3d, x::B8G8R8A8_UNORM, C::P8, 1, 4),
        d::A8P8 => f(d3d, x::B8G8R8A8_UNORM, C::A8P8, 2, 4),
        d::V8U8 => f(d3d, x::R8G8B8A8_SNORM, C::V8U8, 2, 4),
        d::Q8W8V8U8 => f(d3d, x::R8G8B8A8_SNORM, C::None, 4, 4),
        d::A2B10G10R10 => rt(f(d3d, x::R10G10B10A2_UNORM, C::None, 4, 4)),
        d::A2R10G10B10 => f(d3d, x::R10G10B10A2_UNORM, C::A2R10G10B10, 4, 4),
        d::G16R16 => rt(f(d3d, x::R16G16_UNORM, C::None, 4, 4)),
        d::A16B16G16R16 => rt(f(d3d, x::R16G16B16A16_UNORM, C::None, 8, 8)),
        d::R16F => rt(f(d3d, x::R16_FLOAT, C::None, 2, 2)),
        d::G16R16F => rt(f(d3d, x::R16G16_FLOAT, C::None, 4, 4)),
        d::A16B16G16R16F => rt(f(d3d, x::R16G16B16A16_FLOAT, C::None, 8, 8)),
        d::R32F => rt(f(d3d, x::R32_FLOAT, C::None, 4, 4)),
        d::G32R32F => rt(f(d3d, x::R32G32_FLOAT, C::None, 8, 8)),
        d::A32B32G32R32F => rt(f(d3d, x::R32G32B32A32_FLOAT, C::None, 16, 16)),
        d::DXT1 => bc(d3d, 71, 8),            // BC1_UNORM
        d::DXT2 | d::DXT3 => bc(d3d, 74, 16), // BC2_UNORM
        d::DXT4 | d::DXT5 => bc(d3d, 77, 16), // BC3_UNORM
        d::D16 | d::D16_LOCKABLE => ds(d3d, x::D16_UNORM, 2, false),
        d::D32 | d::D32F_LOCKABLE => ds(d3d, x::D32_FLOAT, 4, false),
        d::D24X8 => ds(d3d, x::D24_UNORM_S8_UINT, 4, false),
        d::D24S8 | d::D24FS8 | d::D24X4S4 | d::D15S1 => ds(d3d, x::D24_UNORM_S8_UINT, 4, true),
        d::YUY2 | d::UYVY => yuv(d3d),
        d::ATI1 => ati(d3d, 8),
        d::ATI2 => ati(d3d, 16),
        // d3d9-tables-o.md OC-4a, OM-1a: the scratch pool's D3DFORMAT members outside table
        // O-1; A1 is one bit per texel, a byte per 8 texels
        d::L6V5U5 | d::CXV8U8 | d::G8R8_G8B8 | d::R8G8_B8G8 => scratch_only(d3d, 2, 1),
        d::A2W10V10U10 | d::V16U16 | d::X8L8V8U8 | d::D32_LOCKABLE => scratch_only(d3d, 4, 1),
        d::Q16W16V16U16 | d::MULTI2_ARGB8 => scratch_only(d3d, 8, 1),
        d::S8_LOCKABLE => scratch_only(d3d, 1, 1),
        d::A1 => scratch_only(d3d, 1, 8),
        // OC-4a, OM-1a (Windows run 17): a scratch texture of any kind, one byte per texel
        d::BINARYBUFFER => scratch_only(d3d, 1, 1),
        _ => return None,
    })
}

/// The format table's optional rows, each behind its switch: ATI1N / ATI2N as BC4 / BC5
/// (`ati`, VMMATE_D3D9_CAPS, block C9), the [`depth_texture`] formats (`msaa`,
/// VMMATE_D3D9_MSAA, block M9) and the compatibility answers of block D9a (`compat`,
/// VMMATE_D3D9_COMPAT: X8L8V8U8, vertex texture fetch). The default is [`info`]'s table alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ext {
    pub ati: bool,
    pub msaa: bool,
    pub compat: bool,
    /// [`native`]'s rows (VMMATE_D3D9_NATIVE_FMT, executor protocol 1.37).
    pub native: bool,
}

impl Ext {
    /// Only the ATI rows (`on`).
    pub const fn ati(on: bool) -> Ext {
        Ext {
            ati: on,
            msaa: false,
            compat: false,
            native: false,
        }
    }
    /// Only the depth-texture rows (`on`).
    pub const fn msaa(on: bool) -> Ext {
        Ext {
            ati: false,
            msaa: on,
            compat: false,
            native: false,
        }
    }
    /// Only the D9a compatibility answers (`on`).
    pub const fn compat(on: bool) -> Ext {
        Ext {
            ati: false,
            msaa: false,
            compat: on,
            native: false,
        }
    }
}

/// [`info`] with the rows `ext` turns on: ATI1N / ATI2N become BC4 / BC5
/// ([`ati_bc`]; d3d9-tables-o.md OF-8, d3d9-tables.md AT-2), INTZ / DF24 / DF16 become depth
/// textures ([`depth_texture`]; OF-5); X8L8V8U8 with `compat` is OF-7. The base lookup is OF-3
/// (table O-1).
pub fn info_ext(d3d: u32, ext: Ext) -> Option<Format> {
    use d3dfmt as d;
    match d3d {
        d::ATI1 if ext.ati => Some(ati_bc(d3d, 80, 8)), // BC4_UNORM
        d::ATI2 if ext.ati => Some(ati_bc(d3d, 83, 16)), // BC5_UNORM
        // d3d9-tables-o.md OF-7: with VMMATE_D3D9_COMPAT a row of class g (sampled only: no
        // render target, no sRGB, no generated mipmaps), 4 bytes per texel (table O-2). A
        // shader reads (U, V, L, 1): U in red and V in green, signed, the value / 127 (-128 too
        // reads -1); L in blue, unsigned, the value / 255 with all 8 bits. An 8-bit signed
        // channel holds 7 bits of L, so [`Conv::X8L8V8U8`] stores 16-bit signed channels.
        d::X8L8V8U8 if ext.compat => Some(f(d3d, dxgi::R16G16B16A16_SNORM, Conv::X8L8V8U8, 4, 8)),
        _ if ext.native && native(d3d).is_some() => native(d3d),
        _ => info(d3d).or_else(|| ext.msaa.then(|| depth_texture(d3d)).flatten()),
    }
}

/// The 8- and 16-bit formats an executor of protocol 1.37 stores at their own size, uploaded
/// without conversion: R5G6B5, A1R5G5B5 and A4R4G4B4 have the same bits as
/// DXGI's B5G6R5, B5G5R5A1 and B4G4R4A4, and A8 becomes A8; the X formats read alpha 1 through
/// the view swizzles of [`Format::view_swizzle`]. Render target support is [`info`]'s (R5G6B5,
/// X1R5G5B5 and A1R5G5B5 as display formats). The 16-bit rows have no sRGB twin, so
/// D3DUSAGE_QUERY_SRGBREAD / SRGBWRITE answer NOTAVAILABLE for them. L8 and A8L8 keep the
/// expanded BGRA8 rows: their sRGB reads (SRGBREAD is available on them, lightmaps use it) need
/// the BGRA8 twin.
pub fn native(d3d: u32) -> Option<Format> {
    use d3dfmt as d;
    use dxgi as x;
    let row = |host, bytes| f(d3d, host, Conv::None, bytes, bytes);
    Some(match d3d {
        d::R5G6B5 => row(x::B5G6R5_UNORM, 2),
        d::X1R5G5B5 | d::A1R5G5B5 => row(x::B5G5R5A1_UNORM, 2),
        d::A4R4G4B4 | d::X4R4G4B4 => row(x::B4G4R4A4_UNORM, 2),
        d::A8 => row(x::A8_UNORM, 1),
        _ => return None,
    })
}

/// Formats a back buffer / display mode may use.
pub fn is_display(d3d: u32) -> bool {
    matches!(
        d3d,
        d3dfmt::A8R8G8B8
            | d3dfmt::X8R8G8B8
            | d3dfmt::R5G6B5
            | d3dfmt::X1R5G5B5
            | d3dfmt::A1R5G5B5
            | d3dfmt::A2R10G10B10
    )
}

/// The depth-texture formats read back raw (INTZ, DF24, DF16; `VMMATE_D3D9_MSAA`, block M9):
/// depth formats of `D3DUSAGE_DEPTHSTENCIL` textures that shaders sample without comparing
/// (not in [`info`], so they stay unknown to callers that do not ask with [`info_ext`]).
/// The executor stores them as its D3D11 depth formats (D24S8: Depth32Float_Stencil8).
pub fn depth_texture(d3d: u32) -> Option<Format> {
    use d3dfmt as d;
    use dxgi as x;
    Some(match d3d {
        d::INTZ => ds(d3d, x::D24_UNORM_S8_UINT, 4, true),
        d::DF24 => ds(d3d, x::D24_UNORM_S8_UINT, 4, false),
        d::DF16 => ds(d3d, x::D16_UNORM, 2, false),
        _ => return None,
    })
}

/// Whether a pixel shader reads the texture's first channel in all four components:
/// d3d9-tables-o.md OF-11 (the channels are NEEDS-SOURCE, retained). INTZ returns the stored
/// depth in red, green, blue and alpha. DF16 and DF24 return it in red and promise nothing for
/// the other channels, and every other format reads its own channels (OF-9), so they do not
/// replicate.
pub fn replicates(d3d: u32) -> bool {
    d3d == d3dfmt::INTZ
}

/// Back buffer format -> executor format: display formats render to BGRA8 (16-bit and
/// 10-bit back buffers are kept at 8 bits per channel: what the frame file holds anyway).
pub fn back_buffer_host(d3d: u32) -> u32 {
    match d3d {
        d3dfmt::X8R8G8B8 | d3dfmt::R5G6B5 | d3dfmt::X1R5G5B5 => dxgi::B8G8R8X8_UNORM,
        _ => dxgi::B8G8R8A8_UNORM,
    }
}

/// A 256-entry palette (PALETTEENTRY: r, g, b, flags-as-alpha).
pub type Palette = [[u8; 4]; 256];

/// Converts `rows` of D3D9 data (`src`, row pitch `src_pitch`, a `width` x `height`
/// texel region; for DXT whole blocks) into the executor layout (`dst`, tightly packed,
/// `fmt.host_pitch(width)` per row, `height` rows). `palette` is used by P8/A8P8 (missing
/// = opaque white). Short inputs leave the rest of `dst` untouched.
pub fn convert(
    fmt: &Format,
    src: &[u8],
    src_pitch: usize,
    width: u32,
    height: u32,
    dst: &mut [u8],
    palette: Option<&Palette>,
) {
    let (w, h) = (width as usize, height as usize);
    let dp = fmt.host_pitch(width) as usize;
    match fmt.conv {
        Conv::Dxt1 | Conv::Dxt3 | Conv::Dxt5 => {
            decode_dxt(fmt.conv, src, src_pitch, w, h, dst, dp);
            return;
        }
        Conv::None => {
            let row = w * fmt.block_bytes as usize;
            for y in 0..h {
                let (Some(s), Some(d)) = (
                    src.get(y * src_pitch..y * src_pitch + row),
                    dst.get_mut(y * dp..y * dp + row),
                ) else {
                    return;
                };
                d.copy_from_slice(s);
            }
            return;
        }
        _ => {}
    }
    let sb = fmt.block_bytes as usize;
    let db = fmt.host_bytes as usize;
    for y in 0..h {
        let (Some(s), Some(d)) = (
            src.get(y * src_pitch..y * src_pitch + w * sb),
            dst.get_mut(y * dp..y * dp + w * db),
        ) else {
            return;
        };
        for (si, di) in s.chunks_exact(sb).zip(d.chunks_exact_mut(db)) {
            texel(fmt.conv, si, di, palette);
        }
    }
}

fn e5(v: u16) -> u8 {
    let v = (v & 31) as u8;
    (v << 3) | (v >> 2)
}
fn e6(v: u16) -> u8 {
    let v = (v & 63) as u8;
    (v << 2) | (v >> 4)
}
fn e4(v: u16) -> u8 {
    let v = (v & 15) as u8;
    (v << 4) | v
}
fn e3(v: u8) -> u8 {
    let v = v & 7;
    (v << 5) | (v << 2) | (v >> 1)
}
fn e2(v: u8) -> u8 {
    let v = v & 3;
    (v << 6) | (v << 4) | (v << 2) | v
}

/// One texel: BGRA8 out unless the conversion says otherwise.
fn texel(c: Conv, s: &[u8], d: &mut [u8], palette: Option<&Palette>) {
    let u16le = |s: &[u8]| u16::from_le_bytes([s[0], s[1]]);
    let bgra = |d: &mut [u8], b: u8, g: u8, r: u8, a: u8| d.copy_from_slice(&[b, g, r, a]);
    match c {
        Conv::ForceAlphaRgba8 => bgra(d, s[0], s[1], s[2], 255),
        Conv::R8G8B8 => bgra(d, s[0], s[1], s[2], 255),
        Conv::R5G6B5 => {
            let v = u16le(s);
            bgra(d, e5(v), e6(v >> 5), e5(v >> 11), 255)
        }
        Conv::X1R5G5B5 | Conv::A1R5G5B5 => {
            let v = u16le(s);
            let a = if c == Conv::X1R5G5B5 || v & 0x8000 != 0 {
                255
            } else {
                0
            };
            bgra(d, e5(v), e5(v >> 5), e5(v >> 10), a)
        }
        Conv::A4R4G4B4 | Conv::X4R4G4B4 => {
            let v = u16le(s);
            let a = if c == Conv::X4R4G4B4 {
                255
            } else {
                e4(v >> 12)
            };
            bgra(d, e4(v), e4(v >> 4), e4(v >> 8), a)
        }
        Conv::R3G3B2 => bgra(d, e2(s[0]), e3(s[0] >> 2), e3(s[0] >> 5), 255),
        Conv::A8R3G3B2 => bgra(d, e2(s[0]), e3(s[0] >> 2), e3(s[0] >> 5), s[1]),
        Conv::A8 => bgra(d, 0, 0, 0, s[0]),
        Conv::L8 => bgra(d, s[0], s[0], s[0], 255),
        Conv::A8L8 => bgra(d, s[0], s[0], s[0], s[1]),
        Conv::A4L4 => {
            let l = e4(u16::from(s[0]));
            bgra(d, l, l, l, e4(u16::from(s[0] >> 4)))
        }
        Conv::L16 => {
            d[0..2].copy_from_slice(&s[0..2]);
            d[2..4].copy_from_slice(&s[0..2]);
            d[4..6].copy_from_slice(&s[0..2]);
            d[6..8].copy_from_slice(&[0xff, 0xff]);
        }
        Conv::A2R10G10B10 => {
            let v = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
            let (b, g, r, a) = (v & 0x3ff, (v >> 10) & 0x3ff, (v >> 20) & 0x3ff, v >> 30);
            d.copy_from_slice(&(r | (g << 10) | (b << 20) | (a << 30)).to_le_bytes());
        }
        Conv::V8U8 => d.copy_from_slice(&[s[0], s[1], 127, 127]),
        Conv::X8L8V8U8 => {
            // nearest of the 32767 steps: U and V v / 127, L l / 255
            let uv = |b: u8| {
                let v = i32::from(b as i8).max(-127);
                (v * 32767 + v.signum() * 63) / 127
            };
            let l = (i32::from(s[2]) * 32767 + 127) / 255;
            for (i, c) in [uv(s[0]), uv(s[1]), l, 32767].into_iter().enumerate() {
                d[2 * i..2 * i + 2].copy_from_slice(&(c as i16).to_le_bytes());
            }
        }
        Conv::P8 | Conv::A8P8 => {
            let e = palette.map_or([255; 4], |p| p[usize::from(s[0])]);
            let a = if c == Conv::A8P8 { s[1] } else { e[3] };
            bgra(d, e[2], e[1], e[0], a)
        }
        Conv::None | Conv::Dxt1 | Conv::Dxt3 | Conv::Dxt5 => {}
    }
}

/// The 4 colours of a DXT colour block (BGRA8); `dxt1` enables the 3-colour + transparent
/// mode when c0 <= c1.
fn dxt_palette(b: &[u8], dxt1: bool) -> [[u8; 4]; 4] {
    let c0 = u16::from_le_bytes([b[0], b[1]]);
    let c1 = u16::from_le_bytes([b[2], b[3]]);
    let rgb = |v: u16| [e5(v), e6(v >> 5), e5(v >> 11)];
    let (a, z) = (rgb(c0), rgb(c1));
    let mix = |n: u16, m: u16, d: u16| -> [u8; 4] {
        let ch = |i: usize| ((u16::from(a[i]) * n + u16::from(z[i]) * m) / d) as u8;
        [ch(0), ch(1), ch(2), 255]
    };
    if c0 > c1 || !dxt1 {
        [
            [a[0], a[1], a[2], 255],
            [z[0], z[1], z[2], 255],
            mix(2, 1, 3),
            mix(1, 2, 3),
        ]
    } else {
        [
            [a[0], a[1], a[2], 255],
            [z[0], z[1], z[2], 255],
            mix(1, 1, 2),
            [0, 0, 0, 0],
        ]
    }
}

fn decode_dxt(
    c: Conv,
    src: &[u8],
    src_pitch: usize,
    w: usize,
    h: usize,
    dst: &mut [u8],
    dp: usize,
) {
    let bb = if c == Conv::Dxt1 { 8 } else { 16 };
    for by in 0..h.div_ceil(4) {
        for bx in 0..w.div_ceil(4) {
            let off = by * src_pitch + bx * bb;
            let Some(block) = src.get(off..off + bb) else {
                return;
            };
            let (alpha, color) = if c == Conv::Dxt1 {
                (None, block)
            } else {
                (Some(&block[..8]), &block[8..])
            };
            let pal = dxt_palette(color, c == Conv::Dxt1);
            let idx = u32::from_le_bytes([color[4], color[5], color[6], color[7]]);
            let alphas: [u8; 16] = match (c, alpha) {
                (Conv::Dxt3, Some(a)) => {
                    let bits = u64::from_le_bytes(a.try_into().unwrap_or([0; 8]));
                    std::array::from_fn(|i| e4(((bits >> (4 * i)) & 15) as u16))
                }
                (Conv::Dxt5, Some(a)) => {
                    let (a0, a1) = (u16::from(a[0]), u16::from(a[1]));
                    let mut bytes = [0u8; 8];
                    bytes[..6].copy_from_slice(&a[2..8]);
                    let bits = u64::from_le_bytes(bytes);
                    std::array::from_fn(|i| {
                        let k = ((bits >> (3 * i)) & 7) as u16;
                        match (k, a0 > a1) {
                            (0, _) => a0 as u8,
                            (1, _) => a1 as u8,
                            (k, true) => (((8 - k) * a0 + (k - 1) * a1) / 7) as u8,
                            (6, false) => 0,
                            (7, false) => 255,
                            (k, false) => (((6 - k) * a0 + (k - 1) * a1) / 5) as u8,
                        }
                    })
                }
                _ => [255; 16],
            };
            for py in 0..4 {
                let y = by * 4 + py;
                if y >= h {
                    break;
                }
                for px in 0..4 {
                    let x = bx * 4 + px;
                    if x >= w {
                        break;
                    }
                    let i = py * 4 + px;
                    let mut t = pal[((idx >> (2 * i)) & 3) as usize];
                    if c != Conv::Dxt1 {
                        t[3] = alphas[i];
                    }
                    let o = y * dp + x * 4;
                    if let Some(d) = dst.get_mut(o..o + 4) {
                        d.copy_from_slice(&t);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The native rows keep the application's layout (same lock pitch as the
    /// expanded rows, no conversion, host texel = D3D texel) and read D3D9's channels through
    /// their view swizzles; without `Ext::native` the expanded rows stay.
    #[test]
    fn native_rows_upload_as_they_are() {
        use vmmate_gpucmd::cmd::swizzle::*;
        let on = Ext {
            native: true,
            ..Ext::default()
        };
        for (d, host, swizzle, x) in [
            (d3dfmt::R5G6B5, dxgi::B5G6R5_UNORM, IDENTITY, false),
            (
                d3dfmt::X1R5G5B5,
                dxgi::B5G5R5A1_UNORM,
                [RED, GREEN, BLUE, ONE],
                true,
            ),
            (d3dfmt::A1R5G5B5, dxgi::B5G5R5A1_UNORM, IDENTITY, false),
            (d3dfmt::A4R4G4B4, dxgi::B4G4R4A4_UNORM, IDENTITY, false),
            (
                d3dfmt::X4R4G4B4,
                dxgi::B4G4R4A4_UNORM,
                [RED, GREEN, BLUE, ONE],
                true,
            ),
            (d3dfmt::A8, dxgi::A8_UNORM, IDENTITY, false),
        ] {
            let n = info_ext(d, on).unwrap();
            let old = info_ext(d, Ext::default()).unwrap();
            assert_eq!((n.host, n.conv), (host, Conv::None), "{d}");
            assert_eq!(n.host_bytes, n.block_bytes, "{d}");
            assert_eq!(n.pitch(37), old.pitch(37), "{d}");
            assert_eq!(n.render_target, old.render_target, "{d}");
            assert_eq!(n.view_swizzle(), swizzle, "{d}");
            assert_eq!(n.x_alpha(), x, "{d}");
            assert_ne!(old.conv, Conv::None, "{d}");
            assert_eq!(old.view_swizzle(), IDENTITY, "{d}");
        }
        assert_eq!(info_ext(d3dfmt::A8R8G8B8, on), info(d3dfmt::A8R8G8B8));
        // L8 and A8L8 keep their BGRA8 rows: sRGB reads need its twin
        for d in [d3dfmt::L8, d3dfmt::A8L8] {
            assert_eq!(info_ext(d, on), info(d), "{d}");
            assert_eq!(info(d).unwrap().host, dxgi::B8G8R8A8_UNORM, "{d}");
        }
    }

    /// The sampled-only rows whose conversion writes alpha 1 store BGRA8, so
    /// their views need no X8 swizzle; X8R8G8B8 and the 16-bit display formats (render
    /// targets) keep the X8 host, whose alpha the device never writes.
    #[test]
    fn alpha_one_conversions_store_bgra8() {
        for d in [d3dfmt::R8G8B8, d3dfmt::X4R4G4B4, d3dfmt::R3G3B2, d3dfmt::L8] {
            assert_eq!(info(d).unwrap().host, dxgi::B8G8R8A8_UNORM, "{d}");
        }
        for d in [d3dfmt::X8R8G8B8, d3dfmt::R5G6B5, d3dfmt::X1R5G5B5] {
            let f = info(d).unwrap();
            assert_eq!(f.host, dxgi::B8G8R8X8_UNORM, "{d}");
            assert!(f.x_alpha(), "{d}");
        }
    }

    /// X8L8V8U8 (VMMATE_D3D9_COMPAT only): d3d9-tables-o.md OF-7.
    #[test]
    fn x8l8v8u8_converts_to_snorm() {
        // without the switch only the scratch pool's row (d3d9-tables-o.md OC-4a)
        assert!(info_ext(d3dfmt::X8L8V8U8, Ext::default()).is_some_and(|f| f.cpu_only));
        let f = info_ext(d3dfmt::X8L8V8U8, Ext::compat(true)).unwrap();
        assert_eq!(
            (f.host, f.block_bytes, f.host_bytes),
            (dxgi::R16G16B16A16_SNORM, 4, 8)
        );
        // amended 13 Nov 2026 (OF-7 at eeed2b4e): 16-bit signed channels, L with all 8 bits
        let src = [0x81, 0x7f, 0xff, 0x55, 0x00, 0x80, 0x01, 0x00];
        let mut dst = [0u8; 16];
        convert(&f, &src, 8, 2, 1, &mut dst, None);
        let c: Vec<i16> = dst
            .chunks(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(c, [-32767, 32767, 32767, 32767, 0, -32767, 128, 32767]);
    }

    /// LK-1a: the reported pitch is the row pitch of the level's layout: per row of texels for
    /// a format that is not a block format, per row of 4 x 4 blocks for DXTn, and (AT-2) one
    /// byte per texel for ATI1N and ATI2N only while VMMATE_D3D9_CAPS=1 offers them. A width
    /// of 0 counts as 1 (our choice; AT-2 is silent), so no pitch is 0, and every pitch fits in
    /// the level's copy; app-sized widths saturate instead of wrapping.
    #[test]
    fn lock_pitch_per_format_kind() {
        let i = |d| info(d).unwrap();
        assert_eq!(i(d3dfmt::A8R8G8B8).lock_pitch(7), 28);
        assert_eq!(i(d3dfmt::R5G6B5).lock_pitch(5), 12);
        assert_eq!(i(d3dfmt::DXT1).lock_pitch(128), 32 * 8);
        assert_eq!(i(d3dfmt::DXT5).lock_pitch(5), 2 * 16);
        assert_eq!(i(d3dfmt::YUY2).lock_pitch(6), 12);
        for (d, bytes) in [(d3dfmt::ATI1, 8), (d3dfmt::ATI2, 16)] {
            let off = info_ext(d, Ext::ati(false)).unwrap();
            assert!(!off.broken_pitch());
            assert_eq!(off.lock_pitch(128), 32 * bytes);
            let on = info_ext(d, Ext::ati(true)).unwrap();
            assert!(on.broken_pitch());
            assert_eq!(on.lock_pitch(128), 128);
            assert_eq!(on.lock_pitch(5), 5);
            assert_eq!(on.lock_pitch(0), 1);
            assert_eq!(on.lock_pitch(u32::MAX), u32::MAX);
            for (w, h) in [(0, 0), (1, 1), (5, 3), (128, 128), (16384, 16384)] {
                assert!(on.level_bytes(w, h) >= on.lock_pitch(w) as usize * h.max(1) as usize);
            }
        }
        for d in 0..=200u32 {
            if let Some(f) = info(d) {
                assert!(!f.broken_pitch(), "{d}");
                assert_eq!(f.lock_pitch(9), f.pitch(9), "{d}");
                assert!(f.lock_pitch(0) > 0, "{d}");
                assert_eq!(f.lock_pitch(u32::MAX), f.pitch(u32::MAX), "{d}");
            }
        }
    }

    /// A 16384 x 16384 A32B32G32R32F level is 4 GiB: more than a 32-bit usize. The sizes
    /// saturate instead of wrapping (on i686 the old product wrapped to 0 in release builds), and
    /// image_bytes counts the whole chain in u64 for create_image's limit.
    #[test]
    fn huge_surfaces_do_not_wrap() {
        let f = info(d3dfmt::A32B32G32R32F).unwrap();
        assert_eq!(f.pitch(16384), 262_144);
        let full = 1u64 << 32;
        assert_eq!(
            f.surface_bytes(16384, 16384) as u64,
            full.min(usize::MAX as u64)
        );
        assert_eq!(f.image_bytes(16384, 16384, 1, 1, 1), full);
        assert!(f.image_bytes(16384, 16384, 1, 15, 6) > 6 * full);
        assert!(f.image_bytes(16384, 16384, 2048, 15, 1) > 2048 * full);
        assert_eq!(f.image_bytes(u32::MAX, u32::MAX, u32::MAX, 32, 6), u64::MAX);
        assert_eq!(f.pitch(u32::MAX), 0xffff_fffc);
        assert_eq!(f.host_pitch(u32::MAX), u32::MAX);
        // a small image is unchanged: a 5-texel R5G6B5 row is 12 bytes
        let r = info(d3dfmt::R5G6B5).unwrap();
        assert_eq!(
            (
                r.pitch(5),
                r.surface_bytes(5, 3),
                r.image_bytes(5, 3, 1, 1, 1)
            ),
            (12, 36, 60)
        );
    }

    /// The i686 build: the same 4 GiB level saturates at usize::MAX, which create_image's
    /// image_bytes limit (isize::MAX) refuses first.
    #[cfg(target_pointer_width = "32")]
    #[test]
    fn huge_surfaces_saturate_on_32_bit() {
        let f = info(d3dfmt::A32B32G32R32F).unwrap();
        assert_eq!(f.surface_bytes(16384, 16384), usize::MAX);
        assert_eq!(f.surface_bytes(16384, 8192), 1 << 31);
        assert!(f.image_bytes(16384, 8192, 1, 1, 1) > isize::MAX as u64);
    }

    #[test]
    fn pitches_follow_d3d9() {
        let x = info(d3dfmt::X8R8G8B8).unwrap();
        assert_eq!((x.pitch(13), x.rows(7), x.host_pitch(13)), (52, 7, 52));
        let d = info(d3dfmt::DXT1).unwrap();
        assert_eq!((d.pitch(13), d.rows(7)), (32, 2));
        assert_eq!(info(d3dfmt::DXT5).unwrap().pitch(4), 16);
        assert_eq!(info(d3dfmt::R5G6B5).unwrap().pitch(3), 8);
        assert_eq!(info(d3dfmt::R5G6B5).unwrap().pitch(5), 12);
        assert_eq!(info(d3dfmt::L8).unwrap().pitch(1), 4);
        assert_eq!(info(d3dfmt::R8G8B8).unwrap().pitch(13), 40);
        assert_eq!(info(d3dfmt::YUY2).unwrap().pitch(5), 12);
        assert!(info(d3dfmt::D24S8).unwrap().stencil);
        assert!(info(12345).is_none());
    }

    #[test]
    fn packed_formats_expand_to_bgra() {
        let f = info(d3dfmt::R5G6B5).unwrap();
        let mut out = [0u8; 8];
        // pure red, pure green
        convert(&f, &[0x00, 0xf8, 0xe0, 0x07], 4, 2, 1, &mut out, None);
        assert_eq!(out, [0, 0, 255, 255, 0, 255, 0, 255]);
        let f = info(d3dfmt::A4R4G4B4).unwrap();
        let mut out = [0u8; 4];
        convert(&f, &[0x21, 0x83], 2, 1, 1, &mut out, None);
        assert_eq!(out, [0x11, 0x22, 0x33, 0x88]);
        let f = info(d3dfmt::A1R5G5B5).unwrap();
        convert(&f, &[0x1f, 0x00], 2, 1, 1, &mut out, None);
        assert_eq!(out, [255, 0, 0, 0]);
        let f = info(d3dfmt::A8L8).unwrap();
        convert(&f, &[0x40, 0x80], 2, 1, 1, &mut out, None);
        assert_eq!(out, [0x40, 0x40, 0x40, 0x80]);
        let f = info(d3dfmt::P8).unwrap();
        let mut pal = [[0u8; 4]; 256];
        pal[3] = [10, 20, 30, 40];
        convert(&f, &[3], 1, 1, 1, &mut out, Some(&pal));
        assert_eq!(out, [30, 20, 10, 40]);
    }

    #[test]
    fn rows_honour_the_source_pitch() {
        let f = info(d3dfmt::L8).unwrap();
        let src = [1, 2, 0xee, 0xee, 3, 4, 0xee, 0xee];
        let mut out = [0u8; 16];
        convert(&f, &src, 4, 2, 2, &mut out, None);
        assert_eq!(out[12..16], [4, 4, 4, 255]);
        let f = info(d3dfmt::A8R8G8B8).unwrap();
        let src = [1, 2, 3, 4, 9, 9, 9, 9, 5, 6, 7, 8, 9, 9, 9, 9];
        let mut out = [0u8; 8];
        convert(&f, &src, 8, 1, 2, &mut out, None);
        assert_eq!(out, [1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn dxt_blocks_decode() {
        // DXT1: c0 = white, c1 = black, c0 > c1: indices 0,1,2,3 across row 0
        let block = [0xff, 0xff, 0x00, 0x00, 0b1110_0100, 0, 0, 0];
        let f = decoded_dxt(d3dfmt::DXT1).unwrap();
        let mut out = vec![0u8; 4 * 4 * 4];
        convert(&f, &block, 8, 4, 4, &mut out, None);
        assert_eq!(out[0..4], [255, 255, 255, 255]);
        assert_eq!(out[4..8], [0, 0, 0, 255]);
        assert_eq!(out[8..12], [170, 170, 170, 255]);
        assert_eq!(out[12..16], [85, 85, 85, 255]);
        // DXT1 3-colour mode: c0 <= c1, index 3 transparent black
        let block = [0x00, 0x00, 0xff, 0xff, 0b1100_0000, 0, 0, 0];
        convert(&f, &block, 8, 4, 4, &mut out, None);
        assert_eq!(out[12..16], [0, 0, 0, 0]);
        // DXT5: a0 = 255, a1 = 0, codes 0, 1, 2 (= (6*255 + 1*0)/7 = 218)
        let mut block = [0u8; 16];
        block[0] = 255;
        block[1] = 0;
        block[2] = 0b01_000; // texel0 code 0, texel1 code 1
        block[2] |= 0b10 << 6; // texel2 code 2 (bits 6..8)
        block[8..10].copy_from_slice(&[0xff, 0xff]);
        let f = decoded_dxt(d3dfmt::DXT5).unwrap();
        convert(&f, &block, 16, 4, 4, &mut out, None);
        assert_eq!((out[3], out[7], out[11]), (255, 0, 218));
        // a partial 2x2 texture from one block
        let mut small = vec![0u8; 16];
        convert(&f, &block, 16, 2, 2, &mut small, None);
        assert_eq!(small[3], 255);
    }
}
