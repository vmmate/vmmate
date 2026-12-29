//! View creation (W3b helper): CreateRenderTargetView, CreateShaderResourceView,
//! CreateDepthStencilView and CreateUnorderedAccessView, their ID3D11Device3 *1 variants, and the
//! views' GetDesc / GetDesc1 / GetResource, from 32-bit guest arguments in the call phases of
//! design item 6 (as resource.rs). The behaviour reference is com.rs's create_*_view (and
//! com/dev11x.rs's *1 variants): the same viewdesc resolution, wire descriptions and recorder
//! calls in the same order.
//!
//! The i686 *_VIEW_DESC layouts are u32 words: Format, ViewDimension, (DSV: Flags,) then the
//! union. The *1 descriptions add PlaneSlice after the TEXTURE2D / TEXTURE2DARRAY members; native
//! mode refuses planar textures (resource.rs), so a view's plane is always 0 and GetDesc1 is the
//! description zero-extended.

use vmmate_gpucmd::cmd::{self as gc};

use crate::call::{Res, Stop, hr};
use crate::device::{add_child, expose, lock_of, parts};
use crate::guest::{Fault, Guest};
use crate::objects::{Obj, Sub, View};
use crate::recorder::A8Texture;
use crate::resource::{probe_out, put_out};
use crate::table::{Handle, Kind, Table};
use crate::viewdesc::{self, Dim, Kind as VKind, View as VView};

/// The table kind of a view kind.
fn table_kind(k: VKind) -> Kind {
    match k {
        VKind::RenderTarget => Kind::Rtv,
        VKind::DepthStencil => Kind::Dsv,
        VKind::ShaderResource => Kind::Srv,
        VKind::UnorderedAccess => Kind::Uav,
    }
}

/// The i686 size in words of a kind's *_VIEW_DESC (v1: *_VIEW_DESC1; DSV has none).
fn desc_words(k: VKind, v1: bool) -> usize {
    match (k, v1) {
        (VKind::RenderTarget | VKind::UnorderedAccess, false) => 5,
        (VKind::RenderTarget | VKind::UnorderedAccess, true) => 6,
        (VKind::DepthStencil, _) | (VKind::ShaderResource, false) => 6,
        (VKind::ShaderResource, true) => 7,
    }
}

fn read_desc(g: &impl Guest, at: u32, n: usize) -> Result<[u32; 7], Fault> {
    let mut b = [0u8; 28];
    g.read(at, &mut b[..4 * n])?;
    let mut w = [0u32; 7];
    for (i, x) in w.iter_mut().enumerate().take(n) {
        *x = u32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]);
    }
    Ok(w)
}

/// A *_VIEW_DESC1 as its *_VIEW_DESC and its PlaneSlice (dev11x.rs create_*_view1).
fn from_desc1(k: VKind, w: &[u32; 7]) -> ([u32; 6], u32) {
    let mut d = [0u32; 6];
    d[..2].copy_from_slice(&w[..2]);
    // the TEXTURE2D / TEXTURE2DARRAY members: their words before PlaneSlice
    let (tex2d, tex2d_array) = match k {
        VKind::ShaderResource => (2, 4),
        _ => (1, 3),
    };
    let n = match w[1] {
        4 => tex2d,
        5 => tex2d_array,
        _ => {
            let base = desc_words(k, false);
            d[2..base].copy_from_slice(&w[2..base]);
            return (d, 0);
        }
    };
    d[2..2 + n].copy_from_slice(&w[2..2 + n]);
    (d, w[2 + n])
}

fn vview(format: u32, dim: Dim, f: [u32; 4]) -> VView {
    VView {
        format,
        dim,
        mip: f[0],
        mips: f[1],
        first: f[2],
        count: f[3],
        flags: 0,
    }
}

/// com.rs rtv_view / dsv_view / srv_view / uav_view: None for a dimension the kind lacks.
fn parse(k: VKind, w: &[u32; 6]) -> Option<VView> {
    let (f, dim) = (w[0], w[1]);
    let u = &w[2..];
    Some(match k {
        VKind::RenderTarget => match dim {
            1 => vview(f, Dim::Buffer, [0, 0, u[0], u[1]]),
            2 => vview(f, Dim::Tex1D, [u[0], 0, 0, 0]),
            3 => vview(f, Dim::Tex1DArray, [u[0], 0, u[1], u[2]]),
            4 => vview(f, Dim::Tex2D, [u[0], 0, 0, 0]),
            5 => vview(f, Dim::Tex2DArray, [u[0], 0, u[1], u[2]]),
            6 => vview(f, Dim::Tex2DMS, [0; 4]),
            7 => vview(f, Dim::Tex2DMSArray, [0, 0, u[0], u[1]]),
            8 => vview(f, Dim::Tex3D, [u[0], 0, u[1], u[2]]),
            _ => return None,
        },
        VKind::DepthStencil => {
            let u = &w[3..];
            let v = match dim {
                1 => vview(f, Dim::Tex1D, [u[0], 0, 0, 0]),
                2 => vview(f, Dim::Tex1DArray, [u[0], 0, u[1], u[2]]),
                3 => vview(f, Dim::Tex2D, [u[0], 0, 0, 0]),
                4 => vview(f, Dim::Tex2DArray, [u[0], 0, u[1], u[2]]),
                5 => vview(f, Dim::Tex2DMS, [0; 4]),
                6 => vview(f, Dim::Tex2DMSArray, [0, 0, u[0], u[1]]),
                _ => return None,
            };
            VView { flags: w[2], ..v }
        }
        VKind::ShaderResource => match dim {
            1 => vview(f, Dim::Buffer, [0, 0, u[0], u[1]]),
            11 => VView {
                flags: u[2],
                ..vview(f, Dim::BufferEx, [0, 0, u[0], u[1]])
            },
            2 => vview(f, Dim::Tex1D, [u[0], u[1], 0, 0]),
            3 => vview(f, Dim::Tex1DArray, [u[0], u[1], u[2], u[3]]),
            4 => vview(f, Dim::Tex2D, [u[0], u[1], 0, 0]),
            5 => vview(f, Dim::Tex2DArray, [u[0], u[1], u[2], u[3]]),
            6 => vview(f, Dim::Tex2DMS, [0; 4]),
            7 => vview(f, Dim::Tex2DMSArray, [0, 0, u[0], u[1]]),
            8 => vview(f, Dim::Tex3D, [u[0], u[1], 0, 0]),
            9 => vview(f, Dim::Cube, [u[0], u[1], 0, 0]),
            10 => vview(f, Dim::CubeArray, [u[0], u[1], u[2], u[3]]),
            _ => return None,
        },
        VKind::UnorderedAccess => match dim {
            1 => VView {
                flags: u[2],
                ..vview(f, Dim::Buffer, [0, 0, u[0], u[1]])
            },
            2 => vview(f, Dim::Tex1D, [u[0], 0, 0, 0]),
            3 => vview(f, Dim::Tex1DArray, [u[0], 0, u[1], u[2]]),
            4 => vview(f, Dim::Tex2D, [u[0], 0, 0, 0]),
            5 => vview(f, Dim::Tex2DArray, [u[0], 0, u[1], u[2]]),
            8 => vview(f, Dim::Tex3D, [u[0], 0, u[1], u[2]]),
            _ => return None,
        },
    })
}

/// com.rs rtv_desc / dsv_desc / srv_desc / uav_desc: the description GetDesc returns.
fn describe(k: VKind, v: &VView) -> [u32; 6] {
    let (dim, u): (u32, &[u32]) = match k {
        VKind::RenderTarget => match v.dim {
            Dim::Buffer | Dim::BufferEx => (1, &[v.first, v.count]),
            Dim::Tex1D => (2, &[v.mip]),
            Dim::Tex1DArray => (3, &[v.mip, v.first, v.count]),
            Dim::Tex2D | Dim::Cube => (4, &[v.mip]),
            Dim::Tex2DArray | Dim::CubeArray => (5, &[v.mip, v.first, v.count]),
            Dim::Tex2DMS => (6, &[]),
            Dim::Tex2DMSArray => (7, &[v.first, v.count]),
            Dim::Tex3D => (8, &[v.mip, v.first, v.count]),
        },
        VKind::DepthStencil => {
            let (dim, u): (u32, &[u32]) = match v.dim {
                Dim::Tex1D => (1, &[v.mip]),
                Dim::Tex1DArray => (2, &[v.mip, v.first, v.count]),
                Dim::Tex2DArray => (4, &[v.mip, v.first, v.count]),
                Dim::Tex2DMS => (5, &[]),
                Dim::Tex2DMSArray => (6, &[v.first, v.count]),
                _ => (3, &[v.mip]),
            };
            let mut d = [v.format, dim, v.flags, 0, 0, 0];
            d[3..3 + u.len()].copy_from_slice(u);
            return d;
        }
        VKind::ShaderResource => match v.dim {
            Dim::Buffer => (1, &[v.first, v.count]),
            Dim::BufferEx => (11, &[v.first, v.count, v.flags]),
            Dim::Tex1D => (2, &[v.mip, v.mips]),
            Dim::Tex1DArray => (3, &[v.mip, v.mips, v.first, v.count]),
            Dim::Tex2D => (4, &[v.mip, v.mips]),
            Dim::Tex2DArray => (5, &[v.mip, v.mips, v.first, v.count]),
            Dim::Tex2DMS => (6, &[]),
            Dim::Tex2DMSArray => (7, &[v.first, v.count]),
            Dim::Tex3D => (8, &[v.mip, v.mips]),
            Dim::Cube => (9, &[v.mip, v.mips]),
            Dim::CubeArray => (10, &[v.mip, v.mips, v.first, v.count]),
        },
        VKind::UnorderedAccess => match v.dim {
            Dim::Tex1D => (2, &[v.mip]),
            Dim::Tex1DArray => (3, &[v.mip, v.first, v.count]),
            Dim::Tex2D => (4, &[v.mip]),
            Dim::Tex2DArray => (5, &[v.mip, v.first, v.count]),
            Dim::Tex3D => (8, &[v.mip, v.first, v.count]),
            _ => (1, &[v.first, v.count, v.flags]),
        },
    };
    let mut d = [v.format, dim, 0, 0, 0, 0];
    d[2..2 + u.len()].copy_from_slice(u);
    d
}

/// com.rs rtv_wire / dsv_wire / srv_wire: view_desc's defaults, then the dimension's fields.
/// Unordered access views use [uav_wire].
fn wire(k: VKind, d: &[u32; 6], resource: u32) -> gc::ViewDesc {
    let mut v = gc::ViewDesc {
        resource,
        format: d[0],
        dimension: d[1],
        mip: 0,
        mip_levels: 1,
        first_slice: 0,
        slices: 1,
    };
    match k {
        VKind::RenderTarget => {
            let u = &d[2..];
            match d[1] {
                2 | 4 => v.mip = u[0],
                3 | 5 | 8 => (v.mip, v.first_slice, v.slices) = (u[0], u[1], u[2]),
                7 => (v.first_slice, v.slices) = (u[0], u[1]),
                _ => {}
            }
        }
        VKind::DepthStencil => {
            let u = &d[3..];
            match d[1] {
                1 | 3 => v.mip = u[0],
                2 | 4 => (v.mip, v.first_slice, v.slices) = (u[0], u[1], u[2]),
                6 => (v.first_slice, v.slices) = (u[0], u[1]),
                _ => {}
            }
        }
        VKind::ShaderResource => {
            let u = &d[2..];
            match d[1] {
                1 | 11 | 2 | 4 | 8 => (v.mip, v.mip_levels) = (u[0], u[1]),
                3 | 5 => {
                    (v.mip, v.mip_levels) = (u[0], u[1]);
                    (v.first_slice, v.slices) = (u[2], u[3]);
                }
                9 => (v.mip, v.mip_levels, v.slices) = (u[0], u[1], 6),
                7 => (v.first_slice, v.slices) = (u[0], u[1]),
                10 => {
                    (v.mip, v.mip_levels) = (u[0], u[1]);
                    (v.first_slice, v.slices) = (u[2], u[3].saturating_mul(6));
                }
                _ => {}
            }
        }
        VKind::UnorderedAccess => {}
    }
    v
}

/// com.rs uav_wire.
fn uav_wire(d: &[u32; 6], resource: u32) -> gc::UavDesc {
    let mut v = gc::UavDesc {
        resource,
        format: d[0],
        dimension: d[1],
        count: 1,
        ..Default::default()
    };
    let u = &d[2..];
    match d[1] {
        1 => (v.first, v.count, v.flags) = (u[0], u[1], u[2]),
        2 | 4 => v.mip = u[0],
        3 | 5 | 8 => (v.mip, v.first, v.count) = (u[0], u[1], u[2]),
        _ => {}
    }
    v
}

/// com.rs a8_view: a render target or unordered access texture view of A8_UNORM stored as R8
/// gets R8_UNORM on the wire (buffer views keep A8).
fn a8_view(format: &mut u32, dimension: u32) {
    if matches!(dimension, 1 | 11)
        || *format != crate::format::A8_UNORM
        || !crate::format::a8_as_r8()
    {
        return;
    }
    *format = crate::format::R8_UNORM;
}

/// The subresources a view covers (com.rs Sub::of and Rtv/Dsv/Srv::sub; unordered access views
/// as render targets).
fn sub_of(k: VKind, d: &[u32; 6]) -> Sub {
    let span = |a: u32, n: u32| (a, a.saturating_add(n));
    let (mip, levels, first, slices) = match k {
        VKind::UnorderedAccess => {
            let u = uav_wire(d, 0);
            (u.mip, 1, u.first, u.count)
        }
        _ => {
            let v = wire(k, d, 0);
            let levels = if k == VKind::ShaderResource {
                v.mip_levels
            } else {
                1
            };
            (v.mip, levels, v.first_slice, v.slices)
        }
    };
    let (buffer, three_d) = match k {
        VKind::RenderTarget | VKind::UnorderedAccess => (d[1] == 1, d[1] == 8),
        VKind::ShaderResource => (matches!(d[1], 1 | 11), d[1] == 8),
        VKind::DepthStencil => (false, false),
    };
    let planes = match k {
        VKind::DepthStencil => u8::from(d[2] & 1 == 0) | (u8::from(d[2] & 2 == 0) << 1),
        // X24_TYPELESS_G8_UINT, X32_TYPELESS_G8X24_UINT: the stencil plane
        VKind::ShaderResource if matches!(d[0], 47 | 22) => 2,
        _ => 1,
    };
    Sub {
        mips: if buffer {
            (0, u32::MAX)
        } else {
            span(mip, levels)
        },
        slices: if buffer || three_d {
            (0, u32::MAX)
        } else {
            span(first, slices.max(1))
        },
        planes,
    }
}

/// A native resource as viewdesc sees it (com.rs resource_info + view_res), its recorder id, and a
/// texture's shape for the A8 UAV note.
fn resource_of(obj: &Obj) -> Option<(viewdesc::Res, u32, Option<A8Texture>)> {
    match obj {
        Obj::Buffer(b) => Some((
            viewdesc::Res {
                dim: 1,
                format: 0,
                mips: 1,
                size: 1,
                samples: 1,
                bind: b.desc.bind,
                misc: b.desc.misc,
                byte_width: b.desc.size,
                stride: b.desc.stride,
                backbuffer: false,
            },
            b.id,
            None,
        )),
        Obj::Texture(x) => {
            let d = &x.desc;
            let three_d = d.dims == 3;
            Some((
                viewdesc::Res {
                    dim: d.dims + 1,
                    format: d.format,
                    mips: d.mips,
                    size: if three_d { d.depth } else { d.array },
                    samples: if d.dims == 2 { d.samples.max(1) } else { 1 },
                    bind: d.bind,
                    misc: d.misc,
                    byte_width: 0,
                    stride: 0,
                    backbuffer: x.backbuffer,
                },
                x.id,
                Some(A8Texture {
                    bind: d.bind,
                    width: d.width,
                    height: d.height,
                    depth: if three_d { d.depth } else { 0 },
                    mips: d.mips.max(1),
                    array: if three_d { 1 } else { d.array.max(1) },
                    misc: d.misc,
                }),
            ))
        }
        _ => None,
    }
}

/// ID3D11Device::Create*View(resource, desc, out), and with v1 the ID3D11Device3 *1 variants.
/// A failure leaves 0 in out (as com.rs clears it); a null out validates only (S_FALSE).
#[allow(
    clippy::too_many_arguments,
    reason = "the COM method's guest arguments"
)]
pub fn create_view(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    kind: VKind,
    v1: bool,
    res: u32,
    desc: u32,
    out: u32,
) -> Res {
    probe_out(g, out)?;
    let given = if desc == 0 {
        None
    } else {
        let w = read_desc(g, desc, desc_words(kind, v1))?;
        let d = if v1 {
            let (d, plane) = from_desc1(kind, &w);
            if plane != 0 {
                return Ok(hr::E_INVALIDARG);
            }
            d
        } else {
            let mut d = [0u32; 6];
            d.copy_from_slice(&w[..6]);
            d
        };
        match parse(kind, &d) {
            Some(v) => Some(v),
            None => return Ok(hr::E_INVALIDARG),
        }
    };
    if res == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    g.read_u32(res)?;
    let Some((rh, _)) = t.resolve(g, res) else {
        return Ok(hr::E_INVALIDARG);
    };
    let Some(mut guard) = lock_of(t, dev)? else {
        return Ok(hr::E_INVALIDARG);
    };
    let Some((st, objs)) = parts(&mut guard) else {
        return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
    };
    if objs.kind(dev) != Some(Kind::Device) {
        return Ok(hr::E_INVALIDARG);
    }
    let Some((info, rid, shape)) = objs
        .body(rh)
        .filter(|(k, _)| k.is_resource())
        .and_then(|(_, b)| resource_of(&b.obj))
    else {
        return Ok(hr::E_INVALIDARG);
    };
    let Some(v) = viewdesc::resolve(kind, &info, given) else {
        return Ok(hr::E_INVALIDARG);
    };
    if out == 0 {
        return Ok(hr::S_FALSE);
    }
    let d = describe(kind, &v);
    let Some(r) = st.recorder.as_mut() else {
        return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
    };
    let id = match kind {
        VKind::RenderTarget => {
            let mut w = wire(kind, &d, rid);
            a8_view(&mut w.format, w.dimension);
            r.create_view(gc::ViewKind::RenderTarget, w)
        }
        VKind::DepthStencil => r.create_view(gc::ViewKind::DepthStencil, wire(kind, &d, rid)),
        VKind::ShaderResource => {
            let w = wire(kind, &d, rid);
            let swizzle = if crate::format::a8_ablate()
                && w.format == crate::format::A8_UNORM
                && !matches!(w.dimension, 1 | 11)
            {
                crate::format::a8_ablated_swizzle(gc::swizzle::IDENTITY)
            } else {
                gc::swizzle::IDENTITY
            };
            r.create_view_swizzled(w, swizzle)
        }
        VKind::UnorderedAccess => {
            let mut w = uav_wire(&d, rid);
            let app_format = w.format;
            a8_view(&mut w.format, w.dimension);
            let a8 = shape.filter(|_| w.format != app_format);
            let id = r.create_uav(w);
            if let Some(s) = a8 {
                r.note_a8_uav(id, rid, s);
            }
            id
        }
    };
    let obj = Obj::View(View {
        id,
        kind,
        resource: rh,
        view: v,
        sub: sub_of(kind, &d),
        samples: info.samples,
        desc: d,
    });
    match add_child(g, &mut guard, table_kind(kind), obj, id) {
        Ok((_, faces)) => {
            guard.objs().hold(rh);
            put_out(g, out, faces.first);
            Ok(hr::S_OK)
        }
        Err(e) => Ok(e),
    }
}

pub fn create_render_target_view(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    res: u32,
    desc: u32,
    out: u32,
) -> Res {
    create_view(t, g, dev, VKind::RenderTarget, false, res, desc, out)
}

pub fn create_render_target_view1(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    res: u32,
    desc: u32,
    out: u32,
) -> Res {
    create_view(t, g, dev, VKind::RenderTarget, true, res, desc, out)
}

pub fn create_shader_resource_view(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    res: u32,
    desc: u32,
    out: u32,
) -> Res {
    create_view(t, g, dev, VKind::ShaderResource, false, res, desc, out)
}

pub fn create_shader_resource_view1(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    res: u32,
    desc: u32,
    out: u32,
) -> Res {
    create_view(t, g, dev, VKind::ShaderResource, true, res, desc, out)
}

pub fn create_depth_stencil_view(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    res: u32,
    desc: u32,
    out: u32,
) -> Res {
    create_view(t, g, dev, VKind::DepthStencil, false, res, desc, out)
}

pub fn create_unordered_access_view(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    res: u32,
    desc: u32,
    out: u32,
) -> Res {
    create_view(t, g, dev, VKind::UnorderedAccess, false, res, desc, out)
}

pub fn create_unordered_access_view1(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    res: u32,
    desc: u32,
    out: u32,
) -> Res {
    create_view(t, g, dev, VKind::UnorderedAccess, true, res, desc, out)
}

/// ID3D11{RenderTarget,ShaderResource,DepthStencil,UnorderedAccess}View::GetDesc, or with v1
/// GetDesc1 (its plane slice 0). A null out, or a handle that is not a live view, writes nothing.
pub fn get_desc(t: &Table, g: &impl Guest, h: Handle, v1: bool, out: u32) -> Result<(), Stop> {
    if out == 0 {
        return Ok(());
    }
    let (kind, d) = {
        let Some(mut guard) = lock_of(t, h)? else {
            return Ok(());
        };
        let objs = guard.objs();
        match objs.body(h) {
            Some((k, b)) if k.is_view() => match &b.obj {
                Obj::View(v) => (v.kind, v.desc),
                _ => return Ok(()),
            },
            _ => return Ok(()),
        }
    };
    if v1 && kind == VKind::DepthStencil {
        return Ok(());
    }
    let mut words = [0u32; 7];
    words[..6].copy_from_slice(&d);
    let bytes: Vec<u8> = words[..desc_words(kind, v1)]
        .iter()
        .flat_map(|w| w.to_le_bytes())
        .collect();
    g.write(out, &bytes)?;
    Ok(())
}

/// ID3D11View::GetResource: the viewed resource's ID3D11Resource face, with a native AddRef. A
/// null out writes nothing.
pub fn get_resource(t: &Table, g: &impl Guest, h: Handle, out: u32) -> Result<(), Stop> {
    if out == 0 {
        return Ok(());
    }
    probe_out(g, out)?;
    let Some(mut guard) = lock_of(t, h)? else {
        return Ok(());
    };
    let dev = guard.handle();
    let mut objs = guard.objs();
    let rh = match objs.body(h) {
        Some((k, b)) if k.is_view() => match &b.obj {
            Obj::View(v) => v.resource,
            _ => return Ok(()),
        },
        _ => return Ok(()),
    };
    let Some(face) = crate::faces::vtable_index("ID3D11Resource").and_then(|v| objs.face(rh, v))
    else {
        return Ok(());
    };
    expose(&mut objs, rh, dev);
    put_out(g, out, face);
    Ok(())
}

#[cfg(test)]
#[path = "views_tests.rs"]
mod tests;
