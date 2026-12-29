//! D3D11 resource creation and Map rules (host-testable): which usage / bind / CPU-access /
//! misc / format / sample combinations the runtime accepts (everything else is
//! E_INVALIDARG), and which Map types a resource allows. Raw D3D11 values.

use crate::format::{format_support_packed16, msaa_quality_levels, support as sup};
use crate::viewdesc::{family, is_typeless};

pub const USAGE_DEFAULT: u32 = 0;
pub const USAGE_IMMUTABLE: u32 = 1;
pub const USAGE_DYNAMIC: u32 = 2;
pub const USAGE_STAGING: u32 = 3;

pub const BIND_VB: u32 = 0x1;
pub const BIND_IB: u32 = 0x2;
pub const BIND_CB: u32 = 0x4;
pub const BIND_SRV: u32 = 0x8;
pub const BIND_SO: u32 = 0x10;
pub const BIND_RTV: u32 = 0x20;
pub const BIND_DSV: u32 = 0x40;
pub const BIND_UAV: u32 = 0x80;

pub const CPU_WRITE: u32 = 0x10000;
pub const CPU_READ: u32 = 0x20000;

const MISC_GENERATE_MIPS: u32 = 0x1;
const MISC_SHARED: u32 = 0x2;
const MISC_CUBE: u32 = 0x4;
const MISC_RAW: u32 = 0x20;
const MISC_STRUCTURED: u32 = 0x40;
const MISC_KEYEDMUTEX: u32 = 0x100;

/// D3D11_MAP values.
pub const MAP_READ: u32 = 1;
pub const MAP_WRITE: u32 = 2;
pub const MAP_READ_WRITE: u32 = 3;
pub const MAP_WRITE_DISCARD: u32 = 4;
pub const MAP_WRITE_NO_OVERWRITE: u32 = 5;

// D3D11_FORMAT_SUPPORT bits
const SUP_SHADER_LOAD: u32 = 0x100;
const SUP_RENDER_TARGET: u32 = 0x4000;
const SUP_DEPTH_STENCIL: u32 = 0x10000;
const SUP_TYPED_UAV: u32 = 0x200_0000;

/// Usage, bind and CPU access agree (D3D11: default resources have no CPU access;
/// immutable ones need initial data and are only read by the GPU; dynamic ones are
/// CPU-written and GPU-read; staging ones are only copied to and from).
pub fn usage_ok(usage: u32, bind: u32, cpu: u32, has_data: bool) -> bool {
    if cpu & !(CPU_READ | CPU_WRITE) != 0 {
        return false;
    }
    let gpu_written = BIND_SO | BIND_RTV | BIND_DSV | BIND_UAV;
    match usage {
        USAGE_DEFAULT => cpu == 0,
        USAGE_IMMUTABLE => has_data && cpu == 0 && bind != 0 && bind & gpu_written == 0,
        USAGE_DYNAMIC => cpu == CPU_WRITE && bind != 0 && bind & gpu_written == 0,
        USAGE_STAGING => bind == 0 && cpu != 0,
        _ => false,
    }
}

/// Whether a resource of `usage` with `cpu` access may be mapped with `map`.
pub fn map_ok(usage: u32, cpu: u32, is_buffer: bool, map: u32) -> bool {
    let dynamic = usage == USAGE_DYNAMIC;
    let read = cpu & CPU_READ != 0;
    let write = cpu & CPU_WRITE != 0;
    match map {
        MAP_READ => read,
        MAP_WRITE => write && !dynamic,
        MAP_READ_WRITE => read && write,
        MAP_WRITE_DISCARD => dynamic,
        MAP_WRITE_NO_OVERWRITE => dynamic && is_buffer,
        _ => false,
    }
}

/// Format support bits of `f`, or of any member of its family when it is typeless.
fn support_with(f: u32, packed16: bool) -> u32 {
    if is_typeless(f) {
        (1..=132u32)
            .filter(|&m| m != f && family(m) == Some(f))
            .fold(0, |s, m| s | format_support_packed16(m, packed16))
    } else {
        format_support_packed16(f, packed16)
    }
}

/// MSAA quality levels of `f` (a typeless family: its best member).
fn quality_levels(f: u32, samples: u32) -> u32 {
    if is_typeless(f) {
        (1..=132u32)
            .filter(|&m| m != f && family(m) == Some(f))
            .map(|m| msaa_quality_levels(m, samples))
            .max()
            .unwrap_or(0)
    } else {
        msaa_quality_levels(f, samples)
    }
}

/// A texture description (1D: height 1, depth 1; 2D: depth 1; 3D: array size 1).
#[derive(Clone, Copy, Debug, Default)]
pub struct Tex {
    /// 1, 2 or 3.
    pub dims: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub mips: u32,
    pub array: u32,
    pub format: u32,
    pub samples: u32,
    pub quality: u32,
    pub usage: u32,
    pub bind: u32,
    pub cpu: u32,
    pub misc: u32,
    /// Initial data was given (with non-null pSysMem).
    pub data: bool,
    /// Initial data was given with a null pSysMem.
    pub bad_data: bool,
}

/// Whether CreateTexture1D/2D/3D accepts `t`.
pub fn texture_ok(t: &Tex) -> bool {
    texture_ok_in(t, crate::format::a8_as_r8(), crate::format::packed16())
}

/// [`texture_ok`], with A8_UNORM stored as R8_UNORM (`crate::format::a8_as_r8`) and packed
/// 16-bit formats (`crate::format::packed16`) given.
fn texture_ok_in(t: &Tex, a8_r8: bool, packed16: bool) -> bool {
    let dim_bit = match t.dims {
        1 => sup::TEXTURE1D,
        2 => sup::TEXTURE2D,
        3 => sup::TEXTURE3D,
        _ => return false,
    };
    let max = match t.dims {
        3 => 2048,
        _ => 16384,
    };
    if t.bad_data
        || t.width == 0
        || t.height == 0
        || t.depth == 0
        || t.array == 0
        || t.width > max
        || t.height > max
        || t.depth > max
        || t.array > 2048
    {
        return false;
    }
    let chain = 32 - t.width.max(t.height).max(t.depth).leading_zeros();
    if t.mips > chain {
        return false;
    }
    if !usage_ok(t.usage, t.bind, t.cpu, t.data) {
        return false;
    }
    if t.bind & (BIND_VB | BIND_IB | BIND_CB | BIND_SO) != 0 {
        return false;
    }
    if t.dims == 3 && t.bind & BIND_DSV != 0 {
        return false;
    }
    if t.bind & BIND_DSV != 0 && t.bind & (BIND_RTV | BIND_UAV) != 0 {
        return false;
    }
    if t.misc & MISC_SHARED != 0 && t.misc & MISC_KEYEDMUTEX != 0 {
        return false;
    }
    if t.misc & MISC_CUBE != 0 && (t.dims != 2 || t.array < 6) {
        return false;
    }
    if t.misc & MISC_GENERATE_MIPS != 0 && t.bind & (BIND_SRV | BIND_RTV) != BIND_SRV | BIND_RTV {
        return false;
    }
    // NV12 / P010: 2D only, even size, one mip, no CPU-accessible arrays (crate::planar)
    if crate::planar::is_planar(t.format)
        && (t.dims != 2
            || !crate::planar::desc_ok(
                t.format, t.width, t.height, t.mips, t.array, t.samples, t.bind, t.cpu,
            ))
    {
        return false;
    }
    // R32_FLOAT_X8X24_TYPELESS and R24_UNORM_X8_TYPELESS are view formats: their textures are
    // the typeless ones (the executor has no storage for these two)
    if matches!(t.format, 21 | 46) {
        return false;
    }
    let mut s = support_with(t.format, packed16);
    if s & dim_bit == 0 {
        return false;
    }
    if t.misc & MISC_CUBE != 0 && s & sup::TEXTURECUBE == 0 {
        return false;
    }
    // A8_UNORM render targets are required from feature level 10 on (the executor draws
    // them as best it can)
    if t.format == 65 {
        s |= SUP_RENDER_TARGET;
        // stored as R8_UNORM, it takes typed UAV stores as R8 does
        if a8_r8 {
            s |= SUP_TYPED_UAV;
        }
    }
    // depth formats are only depth-stencil targets (typed); depth families also views
    let depth = s & SUP_DEPTH_STENCIL != 0;
    let need = [
        (BIND_SRV, SUP_SHADER_LOAD),
        (BIND_RTV, SUP_RENDER_TARGET),
        (BIND_DSV, SUP_DEPTH_STENCIL),
        (BIND_UAV, SUP_TYPED_UAV),
    ];
    // UAV binds go by the family (an sRGB texture may carry UAVs of its linear twin)
    let s_uav = family(t.format).map_or(s, |f| s | support_with(f, packed16));
    for (bind, bit) in need {
        let s = if bind == BIND_UAV { s_uav } else { s };
        if t.bind & bind != 0 && s & bit == 0 {
            // typeless depth families take SRV binds through their colour-view members
            return false;
        }
    }
    if depth && !is_typeless(t.format) && t.bind & (BIND_SRV | BIND_RTV | BIND_UAV) != 0 {
        return false;
    }
    if t.samples == 0 {
        return false;
    }
    if t.samples > 1 {
        if t.dims != 2 || t.mips != 1 || t.cpu != 0 || t.bind & BIND_UAV != 0 {
            return false;
        }
        // the standard and center patterns (0xffffffff, 0xfffffffe) are qualities too
        let pattern = t.quality >= 0xffff_fffe;
        if !pattern && t.quality >= quality_levels(t.format, t.samples) {
            return false;
        }
    } else if t.quality != 0 {
        return false;
    }
    true
}

/// A buffer description.
#[derive(Clone, Copy, Debug, Default)]
pub struct Buf {
    pub size: u32,
    pub usage: u32,
    pub bind: u32,
    pub cpu: u32,
    pub misc: u32,
    pub stride: u32,
    pub data: bool,
    pub bad_data: bool,
}

/// Whether a default-usage buffer may have CPU access: the D3D11.2 runtime (ID3D11Device2, which
/// the device answers) maps default buffers bound only as shader resources or unordered access
/// views (D3D11_FEATURE_D3D11_OPTIONS1 MapOnDefaultBuffers; Wine's test_resource_access expects it
/// of an 11.2 runtime at 11_0).
pub fn default_buffer_cpu_ok(usage: u32, bind: u32, cpu: u32) -> bool {
    usage == USAGE_DEFAULT
        && cpu != 0
        && cpu & !(CPU_READ | CPU_WRITE) == 0
        && bind != 0
        && bind & !(BIND_SRV | BIND_UAV) == 0
}

/// MapOnDefaultTextures (`VMMATE_D3D11_CAPS=next` at feature level 11_0 and up): a default
/// texture may take CPU access when it is bound only as a shader resource and/or unordered
/// access view, single-sampled and not planar (Windows' rule as Wine 11.18's
/// test_resource_access records it). The caller then checks it as one without CPU access.
pub fn default_texture_cpu_ok(t: &Tex) -> bool {
    t.usage == USAGE_DEFAULT
        && t.cpu != 0
        && t.cpu & !(CPU_READ | CPU_WRITE) == 0
        && t.bind != 0
        && t.bind & !(BIND_SRV | BIND_UAV) == 0
        && t.samples <= 1
        && !crate::planar::is_planar(t.format)
}

/// Whether CreateBuffer accepts `b`.
pub fn buffer_ok(b: &Buf) -> bool {
    let cpu = if default_buffer_cpu_ok(b.usage, b.bind, b.cpu) {
        0
    } else {
        b.cpu
    };
    if b.bad_data || b.size == 0 || !usage_ok(b.usage, b.bind, cpu, b.data) {
        return false;
    }
    if b.bind & BIND_DSV != 0 {
        return false;
    }
    if b.bind & BIND_CB != 0 && (!b.size.is_multiple_of(16) || b.size > 65536 * 16) {
        return false;
    }
    if b.misc & MISC_STRUCTURED != 0
        && (b.misc & MISC_RAW != 0
            || b.stride == 0
            || !b.stride.is_multiple_of(4)
            || b.stride > 2048
            || !b.size.is_multiple_of(b.stride)
            || b.bind & (BIND_VB | BIND_IB | BIND_CB) != 0)
    {
        return false;
    }
    if b.misc & MISC_RAW != 0 && b.bind & (BIND_SRV | BIND_UAV) == 0 {
        return false;
    }
    true
}

/// Whether a copy between textures of formats `src` and `dst` is valid on feature `level`:
/// the same format family, R9G9B9E5 with the R32 family, or (10.1+) a block-compressed format
/// and an uncompressed one whose texel is as large as its block. Invalid copies are dropped.
pub fn copy_formats_ok(src: u32, dst: u32, level: u32) -> bool {
    use crate::format::format_info;
    if src == dst {
        return true;
    }
    let fam = |f: u32| family(f).unwrap_or(f);
    if fam(src) == fam(dst) {
        return true;
    }
    let r9 = |a: u32, b: u32| a == 67 && fam(b) == 39;
    if r9(src, dst) || r9(dst, src) {
        return true;
    }
    let (sb, se) = format_info(src);
    let (db, de) = format_info(dst);
    level >= 0xa100 && se != de && sb == db && sb != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usages() {
        assert!(usage_ok(USAGE_DEFAULT, BIND_VB, 0, false));
        assert!(!usage_ok(USAGE_DEFAULT, BIND_VB, CPU_WRITE, false));
        assert!(!usage_ok(USAGE_IMMUTABLE, BIND_VB, 0, false));
        assert!(usage_ok(USAGE_IMMUTABLE, BIND_VB, 0, true));
        assert!(!usage_ok(USAGE_IMMUTABLE, BIND_RTV, 0, true));
        assert!(usage_ok(USAGE_DYNAMIC, BIND_SRV, CPU_WRITE, false));
        assert!(!usage_ok(
            USAGE_DYNAMIC,
            BIND_SRV,
            CPU_WRITE | CPU_READ,
            false
        ));
        assert!(!usage_ok(USAGE_DYNAMIC, 0, CPU_WRITE, false));
        assert!(usage_ok(USAGE_STAGING, 0, CPU_READ, false));
        assert!(!usage_ok(USAGE_STAGING, BIND_SRV, CPU_READ, false));
        assert!(!usage_ok(USAGE_STAGING, 0, 0, false));
    }

    #[test]
    fn maps() {
        assert!(map_ok(
            USAGE_STAGING,
            CPU_READ | CPU_WRITE,
            false,
            MAP_READ_WRITE
        ));
        assert!(!map_ok(USAGE_STAGING, CPU_READ, false, MAP_WRITE));
        assert!(!map_ok(USAGE_DYNAMIC, CPU_WRITE, true, MAP_WRITE));
        assert!(map_ok(
            USAGE_DYNAMIC,
            CPU_WRITE,
            true,
            MAP_WRITE_NO_OVERWRITE
        ));
        assert!(!map_ok(
            USAGE_DYNAMIC,
            CPU_WRITE,
            false,
            MAP_WRITE_NO_OVERWRITE
        ));
        assert!(!map_ok(USAGE_STAGING, CPU_WRITE, false, MAP_WRITE_DISCARD));
    }

    fn t2d(format: u32, array: u32, bind: u32, misc: u32) -> Tex {
        Tex {
            dims: 2,
            width: 512,
            height: 512,
            depth: 1,
            mips: 1,
            array,
            format,
            samples: 1,
            bind,
            misc,
            ..Default::default()
        }
    }

    #[test]
    fn textures_like_wines_table() {
        // (format, array, bind, misc, valid)
        let cases = [
            (1, 1, BIND_VB, 0, false),
            (1, 0, BIND_SRV, 0, false),
            (1, 1, BIND_SRV, 0, true),
            (1, 3, BIND_SRV, MISC_CUBE, false),
            (1, 6, BIND_SRV, MISC_CUBE, true),
            (1, 7, BIND_SRV, MISC_CUBE, true),
            (1, 1, BIND_RTV, 0, true),
            (1, 1, BIND_DSV, 0, false),
            (19, 1, BIND_DSV, 0, true),
            (39, 1, BIND_RTV | BIND_DSV, 0, false),
            (39, 1, BIND_DSV, 0, true),
            (39, 9, BIND_SRV | BIND_DSV, 0, true),
            (39, 1, BIND_DSV | BIND_UAV, 0, false),
            (44, 1, BIND_SRV, 0, true),
            (44, 1, BIND_DSV, 0, true),
            (44, 1, BIND_UAV, 0, false),
            (28, 1, BIND_DSV, 0, false),
            (28, 1, BIND_RTV, MISC_SHARED | MISC_KEYEDMUTEX, false),
            (45, 1, BIND_SRV, 0, false),
            (45, 1, BIND_RTV, 0, false),
            (40, 1, BIND_DSV, 0, true),
            (40, 1, BIND_SRV | BIND_DSV, 0, false),
            (67, 1, BIND_SRV, 0, true),
            (67, 1, BIND_RTV, 0, false),
        ];
        for (f, a, b, m, valid) in cases {
            assert_eq!(
                texture_ok(&t2d(f, a, b, m)),
                valid,
                "format {f} array {a} bind {b:#x} misc {m:#x}"
            );
        }
        let mut ms = t2d(28, 1, BIND_RTV, 0);
        ms.samples = 15;
        assert!(!texture_ok(&ms));
        ms.samples = 4;
        assert!(texture_ok(&ms));
        ms.quality = 1;
        assert!(!texture_ok(&ms));
    }

    #[test]
    fn a8_unordered_access_textures_only_stored_as_r8() {
        // FFXV's cloud shadows: 512x512 A8_UNORM, SRV | RTV | UAV
        let ffxv = t2d(65, 1, BIND_SRV | BIND_RTV | BIND_UAV, 0);
        assert!(
            !texture_ok_in(&ffxv, false, true),
            "Metal's A8Unorm takes no writes"
        );
        assert!(texture_ok_in(&ffxv, true, true));
        assert!(texture_ok_in(
            &t2d(65, 1, BIND_SRV | BIND_RTV, 0),
            false,
            true
        ));
        // only A8: the formats without typed UAVs stay refused
        assert!(
            !texture_ok_in(&t2d(88, 1, BIND_UAV, 0), true, true),
            "B8G8R8X8_UNORM"
        );
        assert!(
            !texture_ok_in(&t2d(67, 1, BIND_UAV, 0), true, true),
            "R9G9B9E5_SHAREDEXP"
        );
    }

    #[test]
    fn texture_dims_match_format_support_and_packed16_rules() {
        use crate::format::format_support;
        for f in 1..=132u32 {
            let s = format_support(f);
            for (dims, bit) in [
                (1, sup::TEXTURE1D),
                (2, sup::TEXTURE2D),
                (3, sup::TEXTURE3D),
            ] {
                let t = Tex {
                    dims,
                    width: 64,
                    height: if dims == 1 { 1 } else { 64 },
                    depth: if dims == 3 { 4 } else { 1 },
                    mips: 1,
                    array: 1,
                    format: f,
                    samples: 1,
                    usage: USAGE_DEFAULT,
                    ..Default::default()
                };
                assert_eq!(
                    texture_ok(&t),
                    s & bit != 0 && !matches!(f, 21 | 46),
                    "format {f} dims {dims} support {s:#x}"
                );
            }
        }
        // Godot's 3D B4G4R4A4 texture (256x128x512, bind SRV)
        let godot = Tex {
            dims: 3,
            width: 256,
            height: 128,
            depth: 512,
            mips: 1,
            array: 1,
            format: 115,
            samples: 1,
            bind: BIND_SRV,
            ..Default::default()
        };
        assert!(texture_ok_in(&godot, true, true));
        assert!(!texture_ok_in(&godot, true, false));
        for f in [85, 86, 115] {
            assert!(
                !texture_ok_in(&t2d(f, 1, BIND_RTV, 0), true, true),
                "{f} RTV"
            );
            assert!(
                !texture_ok_in(&t2d(f, 1, BIND_UAV, 0), true, true),
                "{f} UAV"
            );
        }
        let t3d = |format, bind| Tex {
            dims: 3,
            width: 16,
            height: 16,
            depth: 4,
            mips: 1,
            array: 1,
            format,
            samples: 1,
            bind,
            ..Default::default()
        };
        for f in [40, 44, 19] {
            assert!(!texture_ok(&t3d(f, 0)), "3D depth format {f}");
        }
        for f in [39, 53] {
            assert!(texture_ok(&t3d(f, 0)), "3D typeless {f}");
            assert!(!texture_ok(&t3d(f, BIND_DSV)), "3D DSV {f}");
        }
        assert!(texture_ok(&t3d(98, BIND_SRV)), "3D BC7");
        assert!(texture_ok(&t3d(97, 0)), "3D BC7_TYPELESS");
        assert!(!texture_ok(&t2d(103, 6, BIND_SRV, MISC_CUBE)), "NV12 cube");
    }

    #[test]
    fn bgra8_unordered_access_textures() {
        // FFXIV Dawntrail's DX11 client (2026-10-20): 640x360 B8G8R8A8_UNORM, SRV | RTV | UAV
        let ffxiv = Tex {
            width: 640,
            height: 360,
            ..t2d(87, 1, BIND_SRV | BIND_RTV | BIND_UAV, 0)
        };
        assert!(texture_ok(&ffxiv));
        // its typeless family; the sRGB member as RGBA8's (UAVs of the linear twin)
        assert!(texture_ok(&t2d(90, 1, BIND_UAV, 0)), "B8G8R8A8_TYPELESS");
        assert_eq!(
            texture_ok(&t2d(91, 1, BIND_UAV, 0)),
            texture_ok(&t2d(29, 1, BIND_UAV, 0)),
            "B8G8R8A8_UNORM_SRGB like R8G8B8A8_UNORM_SRGB"
        );
        // BGRX has no typed UAVs (and no family member with them)
        assert!(!texture_ok(&t2d(88, 1, BIND_UAV, 0)), "B8G8R8X8_UNORM");
    }

    #[test]
    fn buffers() {
        let b = Buf {
            size: 1024,
            ..Default::default()
        };
        assert!(buffer_ok(&b));
        assert!(!buffer_ok(&Buf {
            bad_data: true,
            ..b
        }));
        assert!(!buffer_ok(&Buf {
            bind: BIND_CB,
            size: 100,
            ..b
        }));
        assert!(buffer_ok(&Buf {
            bind: BIND_SRV,
            misc: MISC_STRUCTURED,
            stride: 4,
            ..b
        }));
        assert!(!buffer_ok(&Buf {
            bind: BIND_SRV,
            misc: MISC_STRUCTURED,
            stride: 0,
            ..b
        }));
        assert!(!buffer_ok(&Buf {
            bind: BIND_DSV,
            ..b
        }));
        // D3D11.2: default buffers bound only as SRV/UAV may be mapped; others may not
        for bind in [BIND_SRV, BIND_UAV, BIND_SRV | BIND_UAV] {
            for cpu in [CPU_READ, CPU_WRITE, CPU_READ | CPU_WRITE] {
                assert!(
                    buffer_ok(&Buf { bind, cpu, ..b }),
                    "bind {bind:#x} cpu {cpu:#x}"
                );
            }
        }
        for bind in [0, BIND_VB, BIND_CB, BIND_SRV | BIND_RTV, BIND_SRV | BIND_VB] {
            assert!(
                !buffer_ok(&Buf {
                    bind,
                    cpu: CPU_READ,
                    ..b
                }),
                "bind {bind:#x}"
            );
        }
        assert!(!buffer_ok(&Buf {
            bind: BIND_SRV,
            cpu: 0x4,
            ..b
        }));
    }

    #[test]
    fn planar_textures() {
        // Wine's test_nv12 (passes on Windows): odd sizes refused, staging accepted
        const NV12: u32 = 103;
        let mut t = t2d(NV12, 1, BIND_SRV | BIND_RTV, 0);
        assert!(texture_ok(&t));
        for (w, h) in [(641, 480), (640, 481)] {
            assert!(
                !texture_ok(&Tex {
                    width: w,
                    height: h,
                    ..t
                }),
                "{w}x{h}"
            );
        }
        assert!(!texture_ok(&Tex { mips: 2, ..t }));
        assert!(!texture_ok(&Tex {
            bind: BIND_UAV,
            ..t
        }));
        assert!(!texture_ok(&Tex {
            bind: BIND_DSV,
            ..t
        }));
        t = Tex {
            bind: 0,
            usage: USAGE_STAGING,
            cpu: CPU_READ | CPU_WRITE,
            ..t
        };
        assert!(texture_ok(&t));
        assert!(!texture_ok(&Tex { array: 2, ..t }), "CPU-accessible arrays");
        assert!(
            texture_ok(&t2d(NV12, 8, BIND_SRV | 0x200, 0)),
            "decoder arrays"
        );
        assert!(texture_ok(&t2d(104, 1, BIND_SRV, 0)), "P010");
        assert!(!texture_ok(&Tex {
            dims: 3,
            ..t2d(NV12, 1, BIND_SRV, 0)
        }));
    }
}
