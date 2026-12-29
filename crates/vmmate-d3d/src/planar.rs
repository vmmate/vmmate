//! Planar video formats NV12 and P010 (docs/designs/d3d11-planar-video.md): the D3D11 rules
//! (descriptions, views, subresources, the CPU layout of initial data and Map) as pure
//! functions, so the texture objects, the recorder and the executor share one source of
//! truth and the rules are tested without a GPU.
//!
//! D3D11's model: one `ID3D11Texture2D` with two planes, luma (Y, full size) and
//! interleaved chroma (UV, half width and half height). Views pick a plane by format
//! (R8 / R16 the luma plane, R8G8 / R16G16 the chroma plane, UNORM or UINT, for shader-
//! resource and render-target views alike). D3D11 subresource indices do not count planes
//! (`slice * mips + mip`, as for any texture): an update, copy or Map of a subresource covers
//! both planes, the chroma plane at half the box (a box with any odd coordinate does nothing).
//! Initial data and Map of a slice: the luma rows, then the chroma rows, one row pitch for both.
//! (Oracle: Wine's d3d11 test_nv12, which passes on Windows.)
//! VMMate keeps each plane as its own executor texture (a pair of Metal textures, later
//! over the two planes of one IOSurface: '420v' / 'x420'), so every executor path that
//! handles plain 2D textures handles a plane.

/// `DXGI_FORMAT_NV12`: 8-bit 4:2:0, Y plane then interleaved UV.
pub const NV12: u32 = 103;
/// `DXGI_FORMAT_P010`: 10-bit 4:2:0 in the high bits of 16-bit samples, Y then UV.
pub const P010: u32 = 104;

const R8_UNORM: u32 = 61;
const R8_UINT: u32 = 62;
const R8G8_UNORM: u32 = 49;
const R8G8_UINT: u32 = 50;
const R16_UNORM: u32 = 56;
const R16_UINT: u32 = 57;
const R16G16_UNORM: u32 = 35;
const R16G16_UINT: u32 = 36;

/// D3D11_BIND_* bits a planar texture may carry: shader resource, render target, decoder,
/// video encoder.
const BIND_SHADER_RESOURCE: u32 = 0x8;
const BIND_RENDER_TARGET: u32 = 0x20;
const BIND_DECODER: u32 = 0x200;
const BIND_VIDEO_ENCODER: u32 = 0x400;
const PLANAR_BINDS: u32 =
    BIND_SHADER_RESOURCE | BIND_RENDER_TARGET | BIND_DECODER | BIND_VIDEO_ENCODER;

/// A planar format's planes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Planes {
    /// The executor format of each plane (luma, chroma): what its texture is created as.
    pub formats: [u32; 2],
    /// Bytes per element of each plane (a chroma element is one U,V pair).
    pub bytes: [u32; 2],
}

/// The planes of `format`, or None for a non-planar format.
pub fn planes(format: u32) -> Option<Planes> {
    match format {
        NV12 => Some(Planes {
            formats: [R8_UNORM, R8G8_UNORM],
            bytes: [1, 2],
        }),
        P010 => Some(Planes {
            formats: [R16_UNORM, R16G16_UNORM],
            bytes: [2, 4],
        }),
        _ => None,
    }
}

pub fn is_planar(format: u32) -> bool {
    planes(format).is_some()
}

/// The size of plane `plane` of a `width` x `height` planar texture.
pub fn plane_size(plane: u32, width: u32, height: u32) -> (u32, u32) {
    if plane == 0 {
        (width, height)
    } else {
        (width / 2, height / 2)
    }
}

/// A Texture2D description of a planar format is valid (on top of the generic checks):
/// even width and height, one mip level, single-sampled, and only shader-resource,
/// render-target, decoder or video-encoder binding; no arrays with CPU access (D3D11 forbids
/// CPU-accessible planar arrays). `mips` 0 (the full chain) is refused: the chain of any even
/// size has at least two levels.
#[allow(
    clippy::too_many_arguments,
    reason = "checks the D3D11 texture description fields one by one, as the callers hold them"
)]
pub fn desc_ok(
    format: u32,
    width: u32,
    height: u32,
    mips: u32,
    array: u32,
    samples: u32,
    bind: u32,
    cpu: u32,
) -> bool {
    if !is_planar(format) {
        return true;
    }
    !(array > 1 && cpu != 0)
        && width > 0
        && height > 0
        && width.is_multiple_of(2)
        && height.is_multiple_of(2)
        && mips == 1
        && samples <= 1
        && bind & !PLANAR_BINDS == 0
}

/// The plane a view of `view_format` sees on a texture of planar `format`, or None when
/// the format cannot view it (shader-resource and render-target views alike: Windows
/// accepts UINT render-target views of the planes too).
pub fn view_plane(format: u32, view_format: u32) -> Option<u32> {
    let (luma, chroma): (&[u32], &[u32]) = match format {
        NV12 => (&[R8_UNORM, R8_UINT], &[R8G8_UNORM, R8G8_UINT]),
        P010 => (&[R16_UNORM, R16_UINT], &[R16G16_UNORM, R16G16_UINT]),
        _ => return None,
    };
    if luma.contains(&view_format) {
        Some(0)
    } else if chroma.contains(&view_format) {
        Some(1)
    } else {
        None
    }
}

/// The typeless family of plane `plane` of planar `format` (its views are members of it).
pub fn plane_family(format: u32, plane: u32) -> Option<u32> {
    const R8_TYPELESS: u32 = 60;
    const R8G8_TYPELESS: u32 = 48;
    const R16_TYPELESS: u32 = 53;
    const R16G16_TYPELESS: u32 = 33;
    match (format, plane) {
        (NV12, 0) => Some(R8_TYPELESS),
        (NV12, 1) => Some(R8G8_TYPELESS),
        (P010, 0) => Some(R16_TYPELESS),
        (P010, 1) => Some(R16G16_TYPELESS),
        _ => None,
    }
}

/// A box on a planar texture (luma coordinates: left, top, right, bottom) split into the
/// luma box and the chroma box, or None when D3D11 ignores it (any coordinate odd: an
/// UpdateSubresource or CopySubresourceRegion with it does nothing).
pub fn plane_boxes(b: [u32; 4]) -> Option<[[u32; 4]; 2]> {
    if b.iter().any(|v| v % 2 != 0) {
        return None;
    }
    Some([b, b.map(|v| v / 2)])
}

/// A destination point (x, y) of a planar copy, per plane; None when odd (ignored).
pub fn plane_points(x: u32, y: u32) -> Option<[(u32, u32); 2]> {
    (x.is_multiple_of(2) && y.is_multiple_of(2)).then_some([(x, y), (x / 2, y / 2)])
}

/// The CPU layout of one slice of a planar texture (initial data, Map): both planes share
/// `row_pitch`; the chroma rows start at `chroma_offset`; `total` bytes in all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub row_pitch: usize,
    pub luma_rows: usize,
    pub chroma_rows: usize,
    pub chroma_offset: usize,
    pub total: usize,
    /// Bytes of a row that carry samples in each plane (the rest is pitch padding).
    pub row_bytes: [usize; 2],
}

/// The layout of a `width` x `height` slice of planar `format` at `row_pitch` (0: tight).
/// None for a non-planar format or a pitch shorter than a row.
pub fn layout(format: u32, width: u32, height: u32, row_pitch: usize) -> Option<Layout> {
    let p = planes(format)?;
    let row_bytes = [
        width as usize * p.bytes[0] as usize,
        (width / 2) as usize * p.bytes[1] as usize,
    ];
    let pitch = if row_pitch == 0 {
        row_bytes[0]
    } else {
        row_pitch
    };
    if pitch < row_bytes[0] || pitch < row_bytes[1] {
        return None;
    }
    let (luma_rows, chroma_rows) = (height as usize, (height / 2) as usize);
    Some(Layout {
        row_pitch: pitch,
        luma_rows,
        chroma_rows,
        chroma_offset: pitch * luma_rows,
        total: pitch * (luma_rows + chroma_rows),
        row_bytes,
    })
}

/// Split one slice of app memory laid out as `l` into the two planes' tight rows (what
/// each plane texture's upload takes). None when `src` is shorter than the layout (the
/// last row of each plane needs only its sample bytes, not the full pitch).
pub fn split(l: &Layout, src: &[u8]) -> Option<[Vec<u8>; 2]> {
    let mut out = [
        Vec::with_capacity(l.row_bytes[0] * l.luma_rows),
        Vec::with_capacity(l.row_bytes[1] * l.chroma_rows),
    ];
    for (plane, (start, rows)) in [(0, l.luma_rows), (l.chroma_offset, l.chroma_rows)]
        .into_iter()
        .enumerate()
    {
        for y in 0..rows {
            let at = start + y * l.row_pitch;
            out[plane].extend_from_slice(src.get(at..at + l.row_bytes[plane])?);
        }
    }
    Some(out)
}

/// The inverse of [`split`]: tight plane rows into one slice laid out as `l` (Map of a
/// staging texture). Padding bytes are left as they are in `dst`.
pub fn join(l: &Layout, planes: [&[u8]; 2], dst: &mut [u8]) -> Option<()> {
    if dst.len() < l.total {
        return None;
    }
    for (plane, (start, rows)) in [(0, l.luma_rows), (l.chroma_offset, l.chroma_rows)]
        .into_iter()
        .enumerate()
    {
        let rb = l.row_bytes[plane];
        if planes[plane].len() < rb * rows {
            return None;
        }
        for y in 0..rows {
            let at = start + y * l.row_pitch;
            dst[at..at + rb].copy_from_slice(&planes[plane][y * rb..(y + 1) * rb]);
        }
    }
    Some(())
}

/// IOSurface / CoreVideo pixel formats of the planar formats (biplanar, video range):
/// '420v' for NV12, 'x420' for P010 (what VideoToolbox decodes into).
pub fn iosurface_fourcc(format: u32) -> Option<u32> {
    match format {
        NV12 => Some(u32::from_be_bytes(*b"420v")),
        P010 => Some(u32::from_be_bytes(*b"x420")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plane_formats_and_sizes() {
        assert_eq!(planes(NV12).unwrap().formats, [R8_UNORM, R8G8_UNORM]);
        assert_eq!(planes(P010).unwrap().formats, [R16_UNORM, R16G16_UNORM]);
        assert!(planes(87).is_none() && !is_planar(28));
        assert_eq!(plane_size(0, 1920, 1080), (1920, 1080));
        assert_eq!(plane_size(1, 1920, 1080), (960, 540));
    }

    #[test]
    fn descriptions() {
        let ok = desc_ok;
        assert!(ok(
            NV12,
            1920,
            1080,
            1,
            1,
            1,
            BIND_SHADER_RESOURCE | BIND_DECODER,
            0
        ));
        assert!(ok(P010, 3840, 2160, 1, 1, 1, BIND_RENDER_TARGET, 0));
        assert!(ok(NV12, 64, 64, 1, 8, 1, BIND_DECODER, 0), "decoder arrays");
        assert!(
            ok(NV12, 64, 64, 1, 1, 1, 0, 0x30000),
            "staging (CPU read | write)"
        );
        assert!(
            !ok(NV12, 64, 64, 1, 2, 1, 0, 0x20000),
            "CPU-accessible arrays"
        );
        assert!(!ok(NV12, 1921, 1080, 1, 1, 1, 0, 0), "odd width");
        assert!(!ok(NV12, 1920, 1081, 1, 1, 1, 0, 0), "odd height");
        assert!(!ok(NV12, 64, 64, 2, 1, 1, 0, 0), "mip chain");
        assert!(!ok(NV12, 64, 64, 0, 1, 1, 0, 0), "full chain");
        assert!(!ok(NV12, 64, 64, 1, 1, 4, 0, 0), "multisampled");
        assert!(!ok(NV12, 64, 64, 1, 1, 1, 0x40, 0), "depth-stencil binding");
        assert!(!ok(NV12, 64, 64, 1, 1, 1, 0x80, 0), "unordered access");
        assert!(!ok(NV12, 64, 64, 1, 1, 1, 0x1, 0), "vertex-buffer binding");
        assert!(
            ok(28, 3, 3, 0, 9, 4, 0x40, 1),
            "non-planar formats are not judged here"
        );
    }

    #[test]
    fn views_pick_a_plane_by_format() {
        assert_eq!(view_plane(NV12, R8_UNORM), Some(0));
        assert_eq!(view_plane(NV12, R8G8_UNORM), Some(1));
        // Wine's test_nv12 (passes on Windows): R8_UINT / R8G8_UINT SRVs and RTVs
        assert_eq!(view_plane(NV12, R8_UINT), Some(0));
        assert_eq!(view_plane(NV12, R8G8_UINT), Some(1));
        assert_eq!(view_plane(NV12, R16_UNORM), None);
        assert_eq!(view_plane(P010, R16_UNORM), Some(0));
        assert_eq!(view_plane(P010, R16G16_UINT), Some(1));
        assert_eq!(view_plane(P010, R8_UNORM), None);
        assert_eq!(view_plane(NV12, NV12), None);
        assert_eq!(view_plane(28, R8_UNORM), None);
        assert_eq!(plane_family(NV12, 0), Some(60));
        assert_eq!(plane_family(P010, 1), Some(33));
        assert_eq!(plane_family(28, 0), None);
    }

    #[test]
    fn boxes_split_per_plane_and_odd_ones_are_ignored() {
        assert_eq!(
            plane_boxes([10, 20, 14, 26]),
            Some([[10, 20, 14, 26], [5, 10, 7, 13]])
        );
        for odd in [
            [11, 20, 14, 26],
            [10, 21, 14, 26],
            [10, 20, 15, 26],
            [10, 20, 14, 27],
        ] {
            assert_eq!(plane_boxes(odd), None, "{odd:?}");
        }
        assert_eq!(plane_points(4, 6), Some([(4, 6), (2, 3)]));
        assert_eq!(plane_points(3, 6), None);
        assert_eq!(plane_points(4, 7), None);
    }

    #[test]
    fn layout_nv12_and_p010() {
        let l = layout(NV12, 6, 4, 8).unwrap();
        assert_eq!(
            l,
            Layout {
                row_pitch: 8,
                luma_rows: 4,
                chroma_rows: 2,
                chroma_offset: 32,
                total: 48,
                row_bytes: [6, 6],
            }
        );
        // D3D11: rowPitch * (height + height / 2)
        let p = layout(P010, 1920, 1080, 0).unwrap();
        assert_eq!(p.row_pitch, 3840);
        assert_eq!(p.total, 3840 * (1080 + 540));
        assert_eq!(p.row_bytes, [3840, 3840]);
        assert!(layout(NV12, 6, 4, 5).is_none(), "pitch shorter than a row");
        assert!(layout(28, 6, 4, 0).is_none());
    }

    #[test]
    fn split_and_join_round_trip() {
        let l = layout(NV12, 4, 2, 6).unwrap();
        // Y rows: 0..4 / 10..14, padding 0xEE; UV row: 20..24
        let mut src = vec![0xEE; l.total];
        src[0..4].copy_from_slice(&[0, 1, 2, 3]);
        src[6..10].copy_from_slice(&[10, 11, 12, 13]);
        src[12..16].copy_from_slice(&[20, 21, 22, 23]);
        let [y, uv] = split(&l, &src).unwrap();
        assert_eq!(y, vec![0, 1, 2, 3, 10, 11, 12, 13]);
        assert_eq!(uv, vec![20, 21, 22, 23]);
        let mut back = vec![0xEE; l.total];
        join(&l, [&y, &uv], &mut back).unwrap();
        assert_eq!(back, src);
        // the last row needs no padding after it; one byte less is refused
        assert!(split(&l, &src[..l.chroma_offset + 4]).is_some());
        assert!(split(&l, &src[..l.chroma_offset + 3]).is_none());
        assert!(join(&l, [&y, &uv[..3]], &mut back).is_none());
        assert!(join(&l, [&y, &uv], &mut back[..l.total - 1]).is_none());
    }

    #[test]
    fn iosurface_formats() {
        assert_eq!(iosurface_fourcc(NV12), Some(0x3432_3076));
        assert_eq!(iosurface_fourcc(P010), Some(0x7834_3230));
        assert_eq!(iosurface_fourcc(28), None);
    }
}
