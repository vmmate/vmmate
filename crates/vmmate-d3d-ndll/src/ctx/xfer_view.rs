//! The DeviceContext1/2 extras of the transfer family (com.rs 12947-13343): DiscardResource,
//! DiscardView(1), ClearView with its rectangle fills, and the methods com.rs leaves not
//! implemented (SetResourceMinLOD, the DeviceContext2 tiled-resource methods).

use vmmate_gpucmd::cmd as gc;

use super::super::world::World;
use super::{ResInfo, resource_info, wrote_default_buffer};
use crate::clearpack::{self, Plan};
use crate::objects::View;
use crate::recorder::{Upload, Volume};
use crate::table::{Handle, Kind};
use crate::viewdesc::{Dim, View as ViewDesc};

/// ClearView's rectangles upload at most this many bytes at a time.
pub const CLEAR_BAND: usize = 4 << 20;
/// D3D11_BUFFER_UAV_FLAG_RAW.
const UAV_FLAG_RAW: u32 = 0x1;
/// DXGI_FORMAT_R32_UINT.
const R32_UINT: u32 = 42;

/// A method com.rs does not implement: logged once (com.rs nyi).
pub fn nyi(method: &'static str) {
    use std::sync::Mutex;
    static SEEN: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
    let mut s = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !s.contains(&method) {
        s.push(method);
        eprintln!("vmmate-d3d-ndll: {method} not implemented");
    }
}

/// The subresources of a view of mip over array slices first..first + count (count 0: one) of a
/// resource with mips levels and array slices.
pub fn view_subresources(mip: u32, first: u32, count: u32, mips: u32, array: u32) -> Vec<u32> {
    let end = first.saturating_add(count.max(1)).min(array.max(1));
    (first..end)
        .filter_map(|s| s.checked_mul(mips)?.checked_add(mip))
        .collect()
}

pub fn discard_resource(w: &mut World<'_>, r: Option<Handle>) {
    let Some(r) = r else { return };
    let id = resource_info(&w.objs, Some(r)).id;
    w.rec.discard(id);
}

/// Render-target and depth-stencil views discard; other views keep their contents (id 0).
pub fn discard_view(w: &mut World<'_>, v: Option<Handle>) {
    let Some(v) = v else { return };
    let id = w
        .view(Some(v), Kind::Rtv)
        .or_else(|| w.view(Some(v), Kind::Dsv))
        .map_or(0, |v| v.id);
    w.rec.discard(id);
}

/// With rectangles (part of the view) nothing is discarded.
pub fn discard_view1(w: &mut World<'_>, v: Option<Handle>, rects: u32, n: u32) {
    if rects == 0 || n == 0 {
        discard_view(w, v);
    }
}

/// A8_UNORM stored as R8 (a texture view of it).
fn a8_stored_as_r8(f: u32) -> bool {
    f == crate::format::A8_UNORM && crate::format::a8_as_r8()
}

/// ClearView (VMMATE_D3D11_CAPS=next; the caller checked caps11_next, predication and the
/// pointers): render-target and unordered-access views, rects already copied in.
pub fn clear_view(w: &mut World<'_>, v: Option<Handle>, c: [f32; 4], rects: Option<&[[i32; 4]]>) {
    let Some(v) = v else { return };
    let of = |x: &View| (x.id, x.view, x.resource);
    if let Some((id, view, res)) = w.view(Some(v), Kind::Rtv).map(of) {
        clear_view_rtv(w, id, &view, res, c, rects);
    } else if let Some((id, view, res)) = w.view(Some(v), Kind::Uav).map(of) {
        clear_view_uav(w, id, &view, res, c, rects);
    }
}

fn clear_view_rtv(
    w: &mut World<'_>,
    id: u32,
    rtv: &ViewDesc,
    res: Handle,
    c: [f32; 4],
    rects: Option<&[[i32; 4]]>,
) {
    let d = rtv.dim;
    let info = resource_info(&w.objs, Some(res));
    if info.id == 0 {
        return;
    }
    let mip = rtv.mip;
    let (wd, ht) = match info.shape {
        Some(shape) if d != Dim::Buffer => {
            let g = shape.sub(mip);
            (g.extent.right, g.extent.bottom)
        }
        _ => (u32::MAX, u32::MAX),
    };
    let plan = clearpack::plan(wd, ht, rects);
    if matches!(plan, Plan::Rects(_)) && (d == Dim::Buffer || d == Dim::Tex3D) {
        return;
    }
    match plan {
        Plan::Nothing => {}
        Plan::Whole => {
            let c = if d != Dim::Buffer && a8_stored_as_r8(rtv.format) {
                crate::format::a8_clear(c)
            } else {
                c
            };
            w.rec.clear_render_target(id, c);
        }
        Plan::Rects(rs) => {
            let Some(shape) = info.shape else { return };
            let g = shape.sub(mip);
            if info.samples > 1 {
                return;
            }
            let Some(texel) = clearpack::encode(rtv.format, c) else {
                return;
            };
            let subs = view_subresources(mip, rtv.first, rtv.count, shape.mips, info.slices);
            fill_rects(w, info.id, &subs, g.extent, &rs, &texel);
        }
    }
}

fn clear_view_uav(
    w: &mut World<'_>,
    id: u32,
    uav: &ViewDesc,
    res: Handle,
    c: [f32; 4],
    rects: Option<&[[i32; 4]]>,
) {
    let d = uav.dim;
    let info: ResInfo = resource_info(&w.objs, Some(res));
    if info.id == 0 {
        return;
    }
    let buffer = d == Dim::Buffer;
    let raw = buffer && uav.flags & UAV_FLAG_RAW != 0;
    let f = if raw { R32_UINT } else { uav.format };
    if f == 0 || buffer != info.shape.is_none() {
        return;
    }
    let mip = uav.mip;
    let (wd, ht, extent) = match info.shape {
        Some(shape) => {
            let g = shape.sub(mip);
            (g.extent.right, g.extent.bottom, g.extent)
        }
        None => (uav.count, 1, gc::Box3::default()),
    };
    match clearpack::plan(wd, ht, rects) {
        Plan::Nothing => {}
        Plan::Whole => {
            let (float, vals) = if clearpack::is_integer(f) {
                (false, clearpack::uav_uint_values(f, c))
            } else if !buffer && a8_stored_as_r8(uav.format) {
                (true, crate::format::a8_clear(c).map(f32::to_bits))
            } else {
                (true, c.map(f32::to_bits))
            };
            w.rec.clear_uav(id, float, vals);
        }
        Plan::Rects(rs) => {
            let Some(texel) = clearpack::encode(f, c) else {
                return;
            };
            match info.shape {
                Some(shape) => {
                    if info.samples > 1 || d == Dim::Tex3D {
                        return;
                    }
                    let subs =
                        view_subresources(mip, uav.first, uav.count, shape.mips, info.slices);
                    fill_rects(w, info.id, &subs, extent, &rs, &texel);
                }
                None => {
                    fill_elements(w, info.id, info.byte_width, uav.first, &rs, &texel);
                    wrote_default_buffer(w, &info);
                }
            }
        }
    }
}

/// ClearView's rectangles on a texture: texel over each of rects in each of subs, after the
/// clears recorded before them, in uploads of at most [CLEAR_BAND].
fn fill_rects(
    w: &mut World<'_>,
    id: u32,
    subs: &[u32],
    extent: gc::Box3,
    rects: &[[u32; 4]],
    texel: &[u8],
) {
    let widest = rects.iter().map(|r| r[2] - r[0]).max().unwrap_or(0);
    let tallest = rects.iter().map(|r| r[3] - r[1]).max().unwrap_or(0);
    let pitch = widest as usize * texel.len();
    let band = ((CLEAR_BAND / pitch.max(1)).max(1) as u32)
        .min(tallest)
        .max(1);
    let Some(data) = clearpack::fill(texel, widest, band) else {
        return;
    };
    let r = &mut *w.rec;
    r.order_after_clears();
    for &sub in subs {
        for &[l, t, right, bottom] in rects {
            let row = (right - l) as usize * texel.len();
            let mut y = t;
            while y < bottom {
                let h = band.min(bottom - y);
                let n = pitch * h as usize;
                let v = Volume {
                    slice: Upload {
                        src: &data[..n],
                        src_pitch: pitch,
                        row_bytes: row,
                        rows: h as usize,
                        block: 1,
                    },
                    slices: 1,
                    depth_pitch: n,
                };
                let b = gc::Box3 {
                    left: l,
                    top: y,
                    front: 0,
                    right,
                    bottom: y + h,
                    back: 1,
                };
                r.update_volume(id, sub, Some(b), extent, &v);
                y += h;
            }
        }
    }
}

/// ClearView's rectangles on a buffer view (its elements left..right from element first), inside
/// the buffer's size bytes whatever the view's element count says.
fn fill_elements(
    w: &mut World<'_>,
    id: u32,
    size: u32,
    first: u32,
    rects: &[[u32; 4]],
    texel: &[u8],
) {
    let t = texel.len().max(1) as u64;
    let per = (CLEAR_BAND as u64 / t).max(1) as u32;
    let Some(data) = clearpack::fill(texel, per, 1) else {
        return;
    };
    let elements = u64::from(size) / t;
    let r = &mut *w.rec;
    r.order_after_clears();
    for &[l, _, right, _] in rects {
        let end = (u64::from(first) + u64::from(right)).min(elements);
        let mut e = u64::from(first) + u64::from(l);
        while e < end {
            let n = u64::from(per).min(end - e);
            r.update_buffer(id, (e * t) as u32, &data[..(n * t) as usize]);
            e += n;
        }
    }
}
