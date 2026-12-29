//! D3D11 view descriptions as the runtime resolves them (host-testable; the COM layer
//! converts D3D11_*_VIEW_DESC to and from [`View`]): the default view of a resource when
//! the app passes none, `-1` ("all remaining") mip and array counts resolved, the format
//! taken from the resource or checked against it, and every range checked. `None` is
//! E_INVALIDARG.
//!
//! Formats are raw DXGI_FORMAT values; dimensions, bind and misc flags raw D3D11 values.

/// Which kind of view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    RenderTarget,
    DepthStencil,
    ShaderResource,
    UnorderedAccess,
}

/// A view's dimension (the union of the four kinds' dimensions).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dim {
    Buffer,
    /// SRV BUFFEREX (raw buffers).
    BufferEx,
    Tex1D,
    Tex1DArray,
    Tex2D,
    Tex2DArray,
    Tex2DMS,
    Tex2DMSArray,
    Tex3D,
    Cube,
    CubeArray,
}

/// The resource a view is created on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Res {
    /// D3D11_RESOURCE_DIMENSION: 1 buffer, 2 1D, 3 2D, 4 3D.
    pub dim: u32,
    pub format: u32,
    pub mips: u32,
    /// Array size (depth for 3D textures).
    pub size: u32,
    pub samples: u32,
    pub bind: u32,
    pub misc: u32,
    pub byte_width: u32,
    pub stride: u32,
    /// A swap chain buffer: render-target views may use the sRGB / linear twin of its
    /// format (DXGI's back buffer cast; shader resource views may not).
    pub backbuffer: bool,
}

/// A view description in kind-independent fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct View {
    pub format: u32,
    pub dim: Dim,
    /// MipSlice (RTV, DSV, UAV) or MostDetailedMip (SRV).
    pub mip: u32,
    /// SRV MipLevels.
    pub mips: u32,
    /// FirstArraySlice / FirstWSlice / First2DArrayFace / FirstElement.
    pub first: u32,
    /// ArraySize / WSize / NumCubes / NumElements.
    pub count: u32,
    /// DSV Flags, UAV and BUFFEREX buffer flags.
    pub flags: u32,
}

impl View {
    pub fn new(format: u32, dim: Dim) -> View {
        View {
            format,
            dim,
            mip: 0,
            mips: 0,
            first: 0,
            count: 0,
            flags: 0,
        }
    }
}

const BUFFER: u32 = 1;
const TEX1D: u32 = 2;
const TEX2D: u32 = 3;
const TEX3D: u32 = 4;
const BIND_SRV: u32 = 0x8;
const BIND_RTV: u32 = 0x20;
const BIND_DSV: u32 = 0x40;
const BIND_UAV: u32 = 0x80;
const MISC_CUBE: u32 = 0x4;
const MISC_RAW: u32 = 0x20;
/// D3D11_BUFFER_UAV_FLAG_RAW / D3D11_BUFFEREX_SRV_FLAG_RAW.
const FLAG_RAW: u32 = 1;
const ALL: u32 = u32::MAX;

/// The TYPELESS format of `f`'s family (`f` itself when it is one); None for formats
/// outside a family (R11G11B10_FLOAT, R9G9B9E5, packed 16-bit, ...).
pub fn family(f: u32) -> Option<u32> {
    Some(match f {
        1..=4 => 1,
        5..=8 => 5,
        9..=14 => 9,
        15..=18 => 15,
        19..=22 => 19,
        23..=25 => 23,
        27..=32 => 27,
        33..=38 => 33,
        39..=43 => 39,
        44..=47 => 44,
        48..=52 => 48,
        53..=59 => 53,
        60..=64 => 60,
        70..=72 => 70,
        73..=75 => 73,
        76..=78 => 76,
        79..=81 => 79,
        82..=84 => 82,
        87 | 90 | 91 => 90,
        88 | 92 | 93 => 92,
        94..=96 => 94,
        97..=99 => 97,
        _ => return None,
    })
}

/// The sRGB / linear counterpart of an 8-bit colour format.
pub fn srgb_twin(f: u32) -> Option<u32> {
    Some(match f {
        28 => 29,
        29 => 28,
        87 => 91,
        91 => 87,
        88 => 93,
        93 => 88,
        _ => return None,
    })
}

/// A TYPELESS format (a view cannot use one, except raw buffer views of R32_TYPELESS).
pub fn is_typeless(f: u32) -> bool {
    family(f) == Some(f)
}

/// Depth-stencil formats (the formats a DSV takes).
pub fn is_depth(f: u32) -> bool {
    matches!(f, 20 | 40 | 45 | 55)
}

/// The resolved description (None: E_INVALIDARG).
pub fn resolve(kind: Kind, r: &Res, view: Option<View>) -> Option<View> {
    let bind = match kind {
        Kind::RenderTarget => BIND_RTV,
        Kind::DepthStencil => BIND_DSV,
        Kind::ShaderResource => BIND_SRV,
        Kind::UnorderedAccess => BIND_UAV,
    };
    if r.bind & bind == 0 {
        return None;
    }
    // A planar texture (NV12, P010) has no implied view and no view of its own format: the
    // view's format picks the plane (crate::planar), which is then viewed like a texture of
    // that plane's typeless family. The caller maps the view to the plane's texture.
    let planar_res;
    let r = if crate::planar::is_planar(r.format) {
        let plane = crate::planar::view_plane(r.format, view?.format)?;
        planar_res = Res {
            format: crate::planar::plane_family(r.format, plane)?,
            ..*r
        };
        &planar_res
    } else {
        r
    };
    let mut v = match view {
        Some(v) => v,
        None => default_view(kind, r)?,
    };
    if !dim_fits(kind, v.dim, r) {
        return None;
    }
    if r.dim == BUFFER {
        return resolve_buffer(kind, r, v);
    }
    // format: the resource's, or one of its family when the resource is typeless
    if v.format == 0 {
        v.format = r.format;
    }
    if is_typeless(v.format) {
        return None;
    }
    if is_typeless(r.format) {
        if family(v.format) != Some(r.format) {
            return None;
        }
    } else if v.format != r.format
        && !(r.backbuffer && kind == Kind::RenderTarget && srgb_twin(v.format) == Some(r.format))
    {
        return None;
    }
    if (kind == Kind::DepthStencil) != is_depth(v.format) {
        return None;
    }
    let srv = kind == Kind::ShaderResource;
    let ms = matches!(v.dim, Dim::Tex2DMS | Dim::Tex2DMSArray);
    if ms {
        v.mip = 0;
        v.mips = 0;
    } else {
        if v.mip >= r.mips.max(1) {
            return None;
        }
        if srv {
            if v.mips == ALL {
                v.mips = r.mips - v.mip;
            }
            if v.mips == 0 || v.mip.checked_add(v.mips)? > r.mips {
                return None;
            }
        }
    }
    match v.dim {
        Dim::Tex1DArray | Dim::Tex2DArray | Dim::Tex2DMSArray => {
            range(&mut v.first, &mut v.count, r.size)?;
        }
        Dim::Tex3D if !srv => {
            let depth = (r.size >> v.mip).max(1);
            range(&mut v.first, &mut v.count, depth)?;
        }
        Dim::Cube => {
            if r.size < 6 || r.misc & MISC_CUBE == 0 {
                return None;
            }
        }
        Dim::CubeArray => {
            if r.misc & MISC_CUBE == 0 || v.first >= r.size {
                return None;
            }
            if v.count == ALL {
                v.count = (r.size - v.first) / 6;
            }
            if v.count == 0 || u64::from(v.first) + u64::from(v.count) * 6 > u64::from(r.size) {
                return None;
            }
        }
        _ => {}
    }
    Some(v)
}

/// `first` within `total` and `count` (ALL: the rest) at least 1 and within it.
fn range(first: &mut u32, count: &mut u32, total: u32) -> Option<()> {
    if *first >= total {
        return None;
    }
    if *count == ALL {
        *count = total - *first;
    }
    (*count != 0 && first.checked_add(*count)? <= total).then_some(())
}

fn resolve_buffer(kind: Kind, r: &Res, v: View) -> Option<View> {
    let raw = v.flags & FLAG_RAW != 0
        && matches!(
            (kind, v.dim),
            (Kind::UnorderedAccess, Dim::Buffer) | (Kind::ShaderResource, Dim::BufferEx)
        );
    let elem = if raw {
        // raw views: R32_TYPELESS over a buffer allowing raw views
        if v.format != 39 || r.misc & MISC_RAW == 0 {
            return None;
        }
        4
    } else if r.stride != 0 && v.format == 0 {
        r.stride
    } else {
        if v.format == 0 || is_typeless(v.format) {
            return None;
        }
        crate::format::format_info(v.format).0
    };
    if elem == 0 {
        return None;
    }
    let elems = r.byte_width / elem;
    if v.count == 0 || u64::from(v.first) + u64::from(v.count) > u64::from(elems) {
        return None;
    }
    Some(v)
}

/// Whether a view of dimension `d` can be created on resource `r`.
fn dim_fits(kind: Kind, d: Dim, r: &Res) -> bool {
    match d {
        Dim::Buffer => r.dim == BUFFER && kind != Kind::DepthStencil,
        Dim::BufferEx => r.dim == BUFFER && kind == Kind::ShaderResource,
        Dim::Tex1D | Dim::Tex1DArray => r.dim == TEX1D,
        Dim::Tex2D | Dim::Tex2DArray => r.dim == TEX2D,
        Dim::Tex2DMS | Dim::Tex2DMSArray => r.dim == TEX2D && kind != Kind::UnorderedAccess,
        Dim::Tex3D => r.dim == TEX3D && kind != Kind::DepthStencil,
        Dim::Cube | Dim::CubeArray => r.dim == TEX2D && kind == Kind::ShaderResource,
    }
}

/// The view a null description stands for.
fn default_view(kind: Kind, r: &Res) -> Option<View> {
    let fmt = r.format;
    let srv = kind == Kind::ShaderResource;
    let mips = if srv { r.mips } else { 0 };
    let mut v = View::new(fmt, Dim::Tex2D);
    v.mips = mips;
    match r.dim {
        BUFFER => {
            // only structured buffers have an implied view (SRV/UAV of every element)
            if r.stride == 0 || !matches!(kind, Kind::ShaderResource | Kind::UnorderedAccess) {
                return None;
            }
            v = View::new(0, Dim::Buffer);
            v.count = r.byte_width / r.stride;
        }
        TEX1D if r.size > 1 => {
            v.dim = Dim::Tex1DArray;
            v.count = r.size;
        }
        TEX1D => v.dim = Dim::Tex1D,
        TEX2D if srv && r.misc & MISC_CUBE != 0 && r.size >= 6 => {
            let cubes = r.size / 6;
            if cubes > 1 {
                v.dim = Dim::CubeArray;
                v.count = cubes;
            } else {
                v.dim = Dim::Cube;
            }
        }
        TEX2D if r.samples > 1 && kind != Kind::UnorderedAccess => {
            if r.size > 1 {
                v.dim = Dim::Tex2DMSArray;
                v.count = r.size;
            } else {
                v.dim = Dim::Tex2DMS;
            }
            v.mips = 0;
        }
        TEX2D if r.size > 1 => {
            v.dim = Dim::Tex2DArray;
            v.count = r.size;
        }
        TEX2D => {}
        TEX3D if kind == Kind::DepthStencil => return None,
        TEX3D => {
            v.dim = Dim::Tex3D;
            if !srv {
                v.count = r.size;
            }
        }
        _ => return None,
    }
    if r.dim != BUFFER && is_typeless(fmt) {
        return None;
    }
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RGBA8: u32 = 28;
    const RGBA8_TL: u32 = 27;
    const RGBA8_SRGB: u32 = 29;
    const RGBA8_UINT: u32 = 30;

    fn tex2d(mips: u32, size: u32, format: u32, bind: u32) -> Res {
        Res {
            dim: TEX2D,
            format,
            mips,
            size,
            samples: 1,
            bind,
            ..Default::default()
        }
    }

    fn v(format: u32, dim: Dim, mip: u32, mips: u32, first: u32, count: u32) -> View {
        View {
            format,
            dim,
            mip,
            mips,
            first,
            count,
            flags: 0,
        }
    }

    #[test]
    fn rtv_defaults_and_ranges() {
        let k = Kind::RenderTarget;
        let r = tex2d(10, 4, RGBA8, BIND_RTV);
        assert_eq!(
            resolve(k, &r, None),
            Some(v(RGBA8, Dim::Tex2DArray, 0, 0, 0, 4))
        );
        assert_eq!(
            resolve(k, &r, Some(v(0, Dim::Tex2DArray, 3, 0, 1, ALL))),
            Some(v(RGBA8, Dim::Tex2DArray, 3, 0, 1, 3))
        );
        // 2DMS views of single-sampled textures are allowed
        assert!(
            resolve(
                k,
                &tex2d(1, 1, RGBA8, BIND_RTV),
                Some(v(0, Dim::Tex2DMS, 0, 0, 0, 0))
            )
            .is_some()
        );
        // invalid: mip out of range, array range, 1D on 2D, typeless view, typeless resource
        let one = tex2d(1, 1, RGBA8, BIND_RTV);
        assert!(resolve(k, &one, Some(v(RGBA8, Dim::Tex2D, 1, 0, 0, 0))).is_none());
        assert!(resolve(k, &one, Some(v(RGBA8, Dim::Tex2DArray, 0, 0, 0, 2))).is_none());
        assert!(resolve(k, &one, Some(v(RGBA8, Dim::Tex1D, 0, 0, 0, 0))).is_none());
        assert!(resolve(k, &one, Some(v(RGBA8_TL, Dim::Tex2D, 0, 0, 0, 0))).is_none());
        let tl = tex2d(1, 1, RGBA8_TL, BIND_RTV);
        assert!(resolve(k, &tl, Some(v(0, Dim::Tex2D, 0, 0, 0, 0))).is_none());
        assert!(resolve(k, &tl, Some(v(RGBA8, Dim::Tex2D, 0, 0, 0, 0))).is_some());
        // without the bind flag
        assert!(resolve(k, &tex2d(1, 1, RGBA8, BIND_SRV), None).is_none());
    }

    #[test]
    fn rtv_3d_slices_per_mip() {
        let r = Res {
            dim: TEX3D,
            format: RGBA8,
            mips: 6,
            size: 8,
            samples: 1,
            bind: BIND_RTV,
            ..Default::default()
        };
        let k = Kind::RenderTarget;
        assert_eq!(
            resolve(k, &r, Some(v(0, Dim::Tex3D, 1, 0, 0, ALL))),
            Some(v(RGBA8, Dim::Tex3D, 1, 0, 0, 4))
        );
        assert_eq!(
            resolve(k, &r, Some(v(0, Dim::Tex3D, 5, 0, 0, ALL))),
            Some(v(RGBA8, Dim::Tex3D, 5, 0, 0, 1))
        );
        assert!(resolve(k, &r, Some(v(0, Dim::Tex3D, 1, 0, 4, ALL))).is_none());
        assert!(resolve(k, &r, Some(v(0, Dim::Tex3D, 1, 0, 0, 8))).is_none());
    }

    #[test]
    fn srv_mips_cubes_formats() {
        let k = Kind::ShaderResource;
        let r = tex2d(10, 4, RGBA8, BIND_SRV);
        assert_eq!(
            resolve(k, &r, Some(v(0, Dim::Tex2DArray, 5, ALL, 0, ALL))),
            Some(v(RGBA8, Dim::Tex2DArray, 5, 5, 0, 4))
        );
        let mut cube = tex2d(2, 9, RGBA8, BIND_SRV);
        cube.misc = MISC_CUBE;
        assert_eq!(
            resolve(k, &cube, None),
            Some(v(RGBA8, Dim::Cube, 0, 2, 0, 0))
        );
        cube.size = 13;
        assert_eq!(
            resolve(k, &cube, None),
            Some(v(RGBA8, Dim::CubeArray, 0, 2, 0, 2))
        );
        cube.size = 8;
        assert_eq!(
            resolve(k, &cube, Some(v(0, Dim::CubeArray, 0, ALL, 0, ALL))),
            Some(v(RGBA8, Dim::CubeArray, 0, 2, 0, 1))
        );
        cube.size = 7;
        assert!(resolve(k, &cube, Some(v(RGBA8, Dim::CubeArray, 0, 1, 2, 1))).is_none());
        // format casts need a typeless resource
        let one = tex2d(1, 1, RGBA8, BIND_SRV);
        assert!(resolve(k, &one, Some(v(RGBA8_UINT, Dim::Tex2D, 0, 1, 0, 0))).is_none());
        assert!(resolve(k, &one, Some(v(RGBA8_SRGB, Dim::Tex2D, 0, 1, 0, 0))).is_none());
        let tl = tex2d(1, 1, RGBA8_TL, BIND_SRV);
        assert!(resolve(k, &tl, Some(v(RGBA8_UINT, Dim::Tex2D, 0, ALL, 0, 0))).is_some());
        assert!(resolve(k, &one, Some(v(RGBA8, Dim::Tex2D, 0, 0, 0, 0))).is_none());
        assert!(resolve(k, &one, Some(v(RGBA8, Dim::Tex2D, 0, 2, 0, 0))).is_none());
    }

    #[test]
    fn buffers() {
        let k = Kind::ShaderResource;
        let plain = Res {
            dim: BUFFER,
            bind: BIND_SRV,
            byte_width: 1024,
            ..Default::default()
        };
        assert!(resolve(k, &plain, None).is_none());
        assert!(resolve(k, &plain, Some(v(2, Dim::Buffer, 0, 0, 0, 64))).is_some());
        assert!(resolve(k, &plain, Some(v(2, Dim::Buffer, 0, 0, 0, 65))).is_none());
        let structured = Res { stride: 4, ..plain };
        assert_eq!(
            resolve(k, &structured, None),
            Some(v(0, Dim::Buffer, 0, 0, 0, 256))
        );
        assert!(
            resolve(
                k,
                &Res { bind: 0, ..plain },
                Some(v(2, Dim::Buffer, 0, 0, 0, 64))
            )
            .is_none()
        );
    }

    #[test]
    fn depth_views() {
        let k = Kind::DepthStencil;
        let d = tex2d(1, 1, 45, BIND_DSV);
        assert_eq!(resolve(k, &d, None), Some(v(45, Dim::Tex2D, 0, 0, 0, 0)));
        let tl = tex2d(1, 1, 44, BIND_DSV);
        assert!(resolve(k, &tl, None).is_none());
        assert!(resolve(k, &tl, Some(v(45, Dim::Tex2D, 0, 0, 0, 0))).is_some());
        assert!(resolve(k, &tex2d(1, 1, RGBA8, BIND_DSV), None).is_none());
    }

    #[test]
    fn planar_views_pick_a_plane_by_format() {
        // Wine's test_nv12 (passes on Windows)
        const NV12: u32 = 103;
        const P010: u32 = 104;
        let nv12 = tex2d(1, 1, NV12, BIND_SRV | BIND_RTV);
        for k in [Kind::ShaderResource, Kind::RenderTarget] {
            assert!(resolve(k, &nv12, None).is_none(), "no implied view");
            assert!(resolve(k, &nv12, Some(v(NV12, Dim::Tex2D, 0, 1, 0, 0))).is_none());
            for f in [61, 62, 49, 50] {
                let got = resolve(k, &nv12, Some(v(f, Dim::Tex2D, 0, 1, 0, 0)));
                assert_eq!(got.map(|v| v.format), Some(f), "{k:?} {f}");
            }
            assert!(resolve(k, &nv12, Some(v(56, Dim::Tex2D, 0, 1, 0, 0))).is_none());
        }
        let p010 = tex2d(1, 4, P010, BIND_SRV);
        assert!(
            resolve(
                Kind::ShaderResource,
                &p010,
                Some(v(35, Dim::Tex2DArray, 0, 1, 1, 2))
            )
            .is_some()
        );
        assert!(
            resolve(
                Kind::ShaderResource,
                &p010,
                Some(v(49, Dim::Tex2D, 0, 1, 0, 0))
            )
            .is_none()
        );
        // the bind flags still rule (no UAVs or DSVs of planes)
        assert!(
            resolve(
                Kind::RenderTarget,
                &p010,
                Some(v(56, Dim::Tex2D, 0, 0, 0, 0))
            )
            .is_none()
        );
        assert!(
            resolve(
                Kind::UnorderedAccess,
                &nv12,
                Some(v(61, Dim::Tex2D, 0, 0, 0, 0))
            )
            .is_none()
        );
    }
}
