//! NV12 / P010 textures (docs/designs/d3d11-planar-video.md, crate::planar): one D3D11
//! texture over two executor textures, the luma plane (`Texture2DData::id`) and the chroma
//! plane (`Texture2DData::chroma`). Creation, views (`resolve_view` maps a plane view to its
//! plane's texture), copies, UpdateSubresource and the Map of staging textures, each per
//! plane; D3D11's rules: a subresource covers both planes, a box with an odd coordinate is
//! ignored. The CPU shadow holds slice 0 in the D3D11 layout (luma rows, then chroma rows,
//! one pitch).

use super::*;
use crate::planar;

/// Plane `plane`'s description: its format and size, the binds the executor needs.
fn plane_desc(desc: &D3D11_TEXTURE2D_DESC, plane: u32) -> D3D11_TEXTURE2D_DESC {
    let p = planar::planes(desc.Format.0 as u32).expect("planar format");
    let (w, h) = planar::plane_size(plane, desc.Width, desc.Height);
    D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        Format: DXGI_FORMAT(p.formats[plane as usize] as i32),
        // decoder / video-encoder binds mean nothing to the executor
        BindFlags: desc.BindFlags
            & (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        ..*desc
    }
}

/// The full box of plane `plane` (one slice).
fn plane_extent(desc: &D3D11_TEXTURE2D_DESC, plane: u32) -> gc::Box3 {
    let (w, h) = planar::plane_size(plane, desc.Width, desc.Height);
    gc::Box3 {
        right: w,
        bottom: h,
        back: 1,
        ..Default::default()
    }
}

/// The plane format and shape a view of `format` on a planar resource sees (for
/// `resolve_view`): (plane texture id, plane format, plane shape).
pub(super) fn view_target(info: &ResInfo, view_format: u32) -> Option<(u32, DXGI_FORMAT, Shape)> {
    let f = info.format.0 as u32;
    let plane = planar::view_plane(f, view_format)?;
    let p = planar::planes(f)?;
    let shape = info.shape?;
    let (w, h) = planar::plane_size(plane, shape.w, shape.h);
    let pf = DXGI_FORMAT(p.formats[plane as usize] as i32);
    let id = if plane == 0 { info.id } else { info.chroma };
    Some((
        id,
        pf,
        Shape {
            w,
            h,
            d: 1,
            mips: 1,
            array: shape.array,
            format: pf,
        },
    ))
}

/// CreateTexture2D of a planar format (validated by `resdesc::texture_ok`): two plane
/// textures, initial data split per slice (each slice's luma rows, then its chroma rows,
/// at SysMemPitch).
pub(super) fn new_planar_texture(
    device: ID3D11Device,
    gpu: &Gpu,
    desc: D3D11_TEXTURE2D_DESC,
    init: *const D3D11_SUBRESOURCE_DATA,
) -> Result<ID3D11Texture2D> {
    let f = desc.Format.0 as u32;
    let l = planar::layout(f, desc.Width, desc.Height, 0).ok_or(Error::from(E_INVALIDARG))?;
    let mut data = vec![0u8; l.total];
    let mut ups: [Vec<(Upload<'_>, gc::Box3)>; 2] = [Vec::new(), Vec::new()];
    if !init.is_null() {
        for slice in 0..desc.ArraySize {
            // SAFETY: one D3D11_SUBRESOURCE_DATA per subresource (D3D11).
            let sd = unsafe { &*init.add(slice as usize) };
            if sd.pSysMem.is_null() {
                break;
            }
            let pitch = match sd.SysMemPitch {
                0 => l.row_bytes[0],
                p => p as usize,
            };
            let sl = planar::layout(f, desc.Width, desc.Height, pitch)
                .ok_or(Error::from(E_INVALIDARG))?;
            for plane in 0..2u32 {
                let (off, rows) = if plane == 0 {
                    (0, sl.luma_rows)
                } else {
                    (sl.chroma_offset, sl.chroma_rows)
                };
                // SAFETY: the app's slice covers both planes at SysMemPitch (D3D11 contract:
                // pitch * (height + height / 2) bytes); `off` is inside it.
                let u = unsafe {
                    app_rows(
                        (sd.pSysMem as *const u8).add(off).cast(),
                        pitch,
                        sl.row_bytes[plane as usize],
                        rows,
                        1,
                    )
                };
                #[cfg(debug_assertions)]
                if let Some(p) = planar::planes(f) {
                    let (pw, ph) = planar::plane_size(plane, desc.Width, desc.Height);
                    debug_assert!(
                        u.src.len()
                            <= crate::format::tight_footprint(
                                p.formats[plane as usize],
                                pw,
                                ph,
                                1,
                                pitch,
                                0,
                            )
                    );
                }
                ups[plane as usize].push((u, plane_extent(&desc, plane)));
            }
            if slice == 0 {
                // the CPU shadow (slice 0, tight pitch)
                let (y, uv) = (&ups[0][0].0, &ups[1][0].0);
                for (plane, u) in [(0usize, y), (1, uv)] {
                    let start = if plane == 0 { 0 } else { l.chroma_offset };
                    for r in 0..u.rows {
                        let from = r * u.src_pitch;
                        let to = start + r * l.row_pitch;
                        let n = l.row_bytes[plane];
                        if let (Some(src), Some(dst)) =
                            (u.src.get(from..from + n), data.get_mut(to..to + n))
                        {
                            dst.copy_from_slice(src);
                        }
                    }
                }
            }
        }
    }
    let (luma, chroma) = (plane_desc(&desc, 0), plane_desc(&desc, 1));
    let (id, chroma_id) = rec(gpu, |r| {
        (
            r.create_texture2d(wire_texture_desc(&luma), &ups[0]),
            r.create_texture2d(wire_texture_desc(&chroma), &ups[1]),
        )
    })
    .unwrap_or((0, 0));
    Ok(Texture2D::com(Arc::new(Texture2DData {
        device: WeakDev::new(&device),
        gpu: gpu.clone(),
        id,
        chroma: chroma_id,
        desc,
        pitch: l.row_pitch as u32,
        data: Mutex::new(data),
        backbuffer: AtomicBool::new(false),
        dxgi_usage: AtomicU32::new(0),
        private: Private::default(),
        gdi: Mutex::new(None),
        shared: None,
        km_held: AtomicBool::new(false),
        _mem: crate::retire2::Held::none(),
    })))
}

/// Where plane `plane`'s rows start in the CPU layout, and how many there are.
fn plane_rows(l: &planar::Layout, plane: usize) -> (usize, usize) {
    if plane == 0 {
        (0, l.luma_rows)
    } else {
        (l.chroma_offset, l.chroma_rows)
    }
}

/// The readback region of plane `plane` (executor texture `id`): the whole plane, tight rows.
fn plane_region(desc: &D3D11_TEXTURE2D_DESC, l: &planar::Layout, plane: usize, id: u32) -> Region {
    Region {
        resource: id,
        subresource: 0,
        extent: plane_extent(desc, plane as u32),
        row_bytes: l.row_bytes[plane],
        rows: plane_rows(l, plane).1,
        slices: 1,
        block: 1,
    }
}

/// A resource's planar texture and its CPU layout, when it is one.
fn planar_of(res: &ID3D11Resource) -> Option<(&Texture2D, planar::Layout)> {
    let t = res.cast_object_ref::<Texture2D>().ok()?;
    if t.chroma == 0 {
        return None;
    }
    let l = planar::layout(t.desc.Format.0 as u32, t.desc.Width, t.desc.Height, 0)?;
    Some((t, l))
}

/// Copy the rows of box `b` (luma coordinates, even) of shadow `src` to (x, y) of shadow
/// `dst`, both planes (both shadows in layout `l`).
fn shadow_copy(
    l: &planar::Layout,
    bpe: [u32; 2],
    src: &[u8],
    dst: &mut [u8],
    b: [u32; 4],
    x: u32,
    y: u32,
) {
    let (Some(boxes), Some(points)) = (planar::plane_boxes(b), planar::plane_points(x, y)) else {
        return;
    };
    for plane in 0..2 {
        let [bl, bt, br, bb] = boxes[plane];
        let (px, py) = points[plane];
        let start = if plane == 0 { 0 } else { l.chroma_offset };
        let n = br.saturating_sub(bl) as usize * bpe[plane] as usize;
        for r in 0..bb.saturating_sub(bt) as usize {
            let so = start + (bt as usize + r) * l.row_pitch + bl as usize * bpe[plane] as usize;
            let dof = start + (py as usize + r) * l.row_pitch + px as usize * bpe[plane] as usize;
            if let (Some(s), Some(d)) = (src.get(so..so + n), dst.get_mut(dof..dof + n)) {
                d.copy_from_slice(s);
            }
        }
    }
}

impl Context_Impl {
    /// CopyResource between planar textures: both planes; the CPU shadow of a mappable
    /// destination follows (what a Map(WRITE) preserves).
    pub(super) fn planar_copy_resource(&self, dst: &ID3D11Resource, src: &ID3D11Resource) {
        let (Some((d, dl)), Some((s, _))) = (planar_of(dst), planar_of(src)) else {
            return; // a planar texture copies only to and from one of its format
        };
        if d.desc.Format != s.desc.Format
            || (d.desc.Width, d.desc.Height, d.desc.ArraySize)
                != (s.desc.Width, s.desc.Height, s.desc.ArraySize)
            || d.desc.Usage == D3D11_USAGE_IMMUTABLE
            || d.id == s.id
        {
            return;
        }
        let (di, dc, si, sc) = (d.id, d.chroma, s.id, s.chroma);
        self.record(|r| {
            r.copy_resource(di, si);
            r.copy_resource(dc, sc);
        });
        if d.desc.CPUAccessFlags != 0 {
            let bytes = s.data.lock().map(|g| g.clone()).unwrap_or_default();
            if let Ok(mut out) = d.data.lock() {
                let n = out.len().min(bytes.len());
                out[..n].copy_from_slice(&bytes[..n]);
            }
        }
        self.planar_read_ahead(d, &dl);
    }

    /// CopySubresourceRegion between planar textures: subresources are slices (both
    /// planes); a box or destination point with an odd coordinate copies nothing.
    #[allow(
        clippy::too_many_arguments,
        reason = "takes CopySubresourceRegion's parameters through to the per-plane copies"
    )]
    pub(super) fn planar_copy_region(
        &self,
        dst: &ID3D11Resource,
        ds: u32,
        x: u32,
        y: u32,
        src: &ID3D11Resource,
        ss: u32,
        b: Option<D3D11_BOX>,
    ) {
        let (Some((d, l)), Some((s, _))) = (planar_of(dst), planar_of(src)) else {
            return;
        };
        if d.desc.Format != s.desc.Format
            || ds >= d.desc.ArraySize
            || ss >= s.desc.ArraySize
            || d.desc.Usage == D3D11_USAGE_IMMUTABLE
        {
            return;
        }
        // a 2D box: z 0, front 0, back 1 (anything else is dropped, as D3D11 drops it)
        if b.is_some_and(|b| b.front != 0 || b.back != 1) {
            return;
        }
        let b = b.map_or([0, 0, s.desc.Width, s.desc.Height], |b| {
            [b.left, b.top, b.right, b.bottom]
        });
        let (Some(boxes), Some(points)) = (planar::plane_boxes(b), planar::plane_points(x, y))
        else {
            return; // D3D11 ignores boxes not aligned to 2
        };
        // an empty box, a box outside the source or a region outside the destination: dropped
        // (never clamped); so is a copy whose regions overlap within one subresource
        let (bw, bh) = (b[2].saturating_sub(b[0]), b[3].saturating_sub(b[1]));
        if bw == 0
            || bh == 0
            || b[2] > s.desc.Width
            || b[3] > s.desc.Height
            || x.checked_add(bw).is_none_or(|r| r > d.desc.Width)
            || y.checked_add(bh).is_none_or(|r| r > d.desc.Height)
            || (d.id == s.id && ds == ss && x < b[2] && b[0] < x + bw && y < b[3] && b[1] < y + bh)
        {
            return;
        }
        let ids = [(d.id, s.id), (d.chroma, s.chroma)];
        self.record(|r| {
            for plane in 0..2 {
                let [bl, bt, br, bb] = boxes[plane];
                let (px, py) = points[plane];
                let wb = gc::Box3 {
                    left: bl,
                    top: bt,
                    front: 0,
                    right: br,
                    bottom: bb,
                    back: 1,
                };
                r.copy_subresource_region(
                    ids[plane].0,
                    ds,
                    [px, py, 0],
                    ids[plane].1,
                    ss,
                    Some(wb),
                );
            }
        });
        if ds == 0 && ss == 0 && d.desc.CPUAccessFlags != 0 {
            let p = planar::planes(d.desc.Format.0 as u32).map_or([1, 2], |p| p.bytes);
            let src_data = s.data.lock().map(|g| g.clone()).unwrap_or_default();
            if let Ok(mut out) = d.data.lock() {
                shadow_copy(&l, p, &src_data, &mut out, b, x, y);
            }
        }
        if ds == 0 {
            self.planar_read_ahead(d, &l);
        }
    }

    /// UpdateSubresource of a planar texture: `sub` is a slice; the app's data is the box's
    /// luma rows, then its chroma rows, at `src_pitch`; a box with an odd coordinate updates
    /// nothing.
    pub(super) fn planar_update(
        &self,
        dst: &ID3D11Resource,
        sub: u32,
        b: Option<D3D11_BOX>,
        src: *const c_void,
        src_pitch: u32,
    ) {
        let Some((t, _)) = planar_of(dst) else { return };
        let Some(p) = planar::planes(t.desc.Format.0 as u32) else {
            return;
        };
        if b.is_some_and(|b| b.front >= b.back || b.back > 1) {
            return;
        }
        let b = b.map_or([0, 0, t.desc.Width, t.desc.Height], |b| {
            [b.left, b.top, b.right, b.bottom]
        });
        let Some(boxes) = planar::plane_boxes(b) else {
            return;
        };
        if b[2] <= b[0] || b[3] <= b[1] || b[2] > t.desc.Width || b[3] > t.desc.Height {
            return;
        }
        let pitch = match src_pitch {
            0 => (b[2] - b[0]) as usize * p.bytes[0] as usize,
            v => v as usize,
        };
        let luma_rows = (b[3] - b[1]) as usize;
        for (plane, pb) in boxes.into_iter().enumerate() {
            let off = if plane == 0 { 0 } else { pitch * luma_rows };
            // SAFETY: the app's data covers the box's luma rows and then its chroma rows at
            // `pitch` (D3D11 contract for planar pSrcData).
            let rows = unsafe { (src as *const u8).add(off) };
            self.planar_update_plane(dst, sub, plane as u32, pb, rows.cast(), pitch);
        }
    }

    /// Writes box `pb` ([left, top, right, bottom] in plane `plane`'s own texels) of one plane
    /// of slice `sub` of a planar texture from `pitch`-apart rows at `src` (D3D12
    /// WriteToSubresource of a plane slice; D3D11's planar UpdateSubresource, per plane).
    /// Refused (false) outside the plane, for an empty box, a bad slice or plane.
    pub(crate) fn planar_update_plane(
        &self,
        dst: &ID3D11Resource,
        sub: u32,
        plane: u32,
        pb: [u32; 4],
        src: *const c_void,
        pitch: usize,
    ) -> bool {
        let Some((t, l)) = planar_of(dst) else {
            return false;
        };
        let Some(p) = planar::planes(t.desc.Format.0 as u32) else {
            return false;
        };
        if plane > 1
            || sub >= t.desc.ArraySize
            || src.is_null()
            || t.desc.Usage == D3D11_USAGE_IMMUTABLE
        {
            return false;
        }
        let extent = plane_extent(&t.desc, plane);
        let [bl, bt, br, bb] = pb;
        if br <= bl || bb <= bt || br > extent.right || bb > extent.bottom {
            return false;
        }
        if sub == 0 && t.desc.CPUAccessFlags & D3D11_CPU_ACCESS_READ.0 as u32 != 0 {
            // see update_subresource: no copy-time readback over this update
            self.drop_ahead(&[(t.id, 0), (t.chroma, 0)], false);
        }
        let row_bytes = (br - bl) as usize * p.bytes[plane as usize] as usize;
        let rows = (bb - bt) as usize;
        let pitch = if pitch == 0 { row_bytes } else { pitch };
        // SAFETY: the caller's rows cover the box at `pitch` (the API's pSrcData contract).
        let u = unsafe { app_rows(src, pitch, row_bytes, rows, 1) };
        debug_assert!(
            u.src.len()
                <= crate::format::tight_footprint(
                    p.formats[plane as usize],
                    br - bl,
                    bb - bt,
                    1,
                    pitch,
                    0,
                )
        );
        let id = if plane == 0 { t.id } else { t.chroma };
        let wb = gc::Box3 {
            left: bl,
            top: bt,
            front: 0,
            right: br,
            bottom: bb,
            back: 1,
        };
        self.record(|r| r.update_volume(id, sub, Some(wb), extent, &Volume::flat(u)));
        if sub != 0 {
            return true; // the CPU shadow holds slice 0
        }
        if let Ok(mut d) = t.data.lock() {
            let start = if plane == 0 { 0 } else { l.chroma_offset };
            for r in 0..u.rows {
                let from = r * u.src_pitch;
                let to = start
                    + (bt as usize + r) * l.row_pitch
                    + bl as usize * p.bytes[plane as usize] as usize;
                if let (Some(s), Some(o)) = (
                    u.src.get(from..from + u.row_bytes),
                    d.get_mut(to..to + u.row_bytes),
                ) {
                    o.copy_from_slice(s);
                }
            }
        }
        true
    }

    /// Map of a planar texture (staging or dynamic: never an array, so only subresource 0):
    /// the CPU shadow in the D3D11 layout (RowPitch for both planes, chroma at RowPitch *
    /// height, DepthPitch the whole slice); a read first reads both planes back.
    pub(super) fn planar_map(
        &self,
        res: &ID3D11Resource,
        sub: u32,
        ty: D3D11_MAP,
        flags: u32,
        out: *mut D3D11_MAPPED_SUBRESOURCE,
    ) -> Result<()> {
        let (t, l) = planar_of(res).ok_or(Error::from(E_INVALIDARG))?;
        if sub != 0 || out.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let mut read = matches!(ty, D3D11_MAP_READ | D3D11_MAP_READ_WRITE)
            && t.desc.CPUAccessFlags & D3D11_CPU_ACCESS_READ.0 as u32 != 0
            && self.executor();
        let keys = [(t.id, 0), (t.chroma, 0)];
        // The GPU wrote neither plane since the last readback (only copies write a staging
        // texture): the shadow holds both, as for other formats.
        if read
            && self
                .ahead
                .lock()
                .is_ok_and(|ra| !ra.off && keys.iter().all(|&k| !ra.gpu_dirty.is_dirty(k)))
        {
            read = false;
        }
        // DO_NOT_WAIT: a readback issued at the copy that the GPU has not finished is
        // DXGI_ERROR_WAS_STILL_DRAWING (checked for both planes before either is taken).
        if read
            && flags & MAP_DO_NOT_WAIT != 0
            && keys.iter().any(|&k| self.ahead_ready(k) == Some(false))
        {
            if self.device_removed() {
                return Err(DXGI_ERROR_DEVICE_REMOVED.into());
            }
            return Err(DXGI_ERROR_WAS_STILL_DRAWING.into());
        }
        if read && let Ok(mut ra) = self.ahead.lock() {
            for k in keys {
                ra.gpu_dirty.clean(k);
            }
        }
        // The readbacks issued at the copy are taken before the texture's data lock (the
        // order of other formats' Map: read-ahead, then data, then the recorder).
        let mut early: [Option<Vec<u8>>; 2] = [None, None];
        if read {
            for (plane, id) in [(0usize, t.id), (1, t.chroma)] {
                let rows = plane_rows(&l, plane).1;
                let mut tmp = vec![0u8; l.row_pitch * rows];
                if self.take_ahead(id, 0, false, |copy| {
                    copy(&mut tmp, l.row_pitch, l.row_pitch * rows)
                })? {
                    early[plane] = Some(tmp);
                }
            }
        }
        let mut d = t.data.lock().map_err(|_| Error::from(E_FAIL))?;
        if read {
            for (plane, id) in [(0usize, t.id), (1, t.chroma)] {
                let (start, rows) = plane_rows(&l, plane);
                let n = l.row_pitch * rows;
                match early[plane].take() {
                    Some(tmp) => {
                        // the last row's padding is not part of the plane: copy what fits
                        let end = (start + n).min(d.len());
                        d[start..end].copy_from_slice(&tmp[..end - start]);
                    }
                    None => {
                        let rg = plane_region(&t.desc, &l, plane, id);
                        let dst = &mut d[start..];
                        self.record(|r| r.readback(&rg, dst, l.row_pitch, n));
                    }
                }
            }
        }
        let m = D3D11_MAPPED_SUBRESOURCE {
            pData: d.as_mut_ptr().cast(),
            RowPitch: l.row_pitch as u32,
            DepthPitch: l.total as u32,
        };
        drop(d);
        if let Ok(mut maps) = self.maps.lock() {
            maps.retain(|m| !(m.id == t.id && m.sub == 0));
            maps.push(Mapped {
                id: t.id,
                sub: 0,
                ty,
                temp: None,
                cpu: None,
                direct: false,
            });
        }
        // SAFETY: checked non-null.
        unsafe { *out = m };
        Ok(())
    }

    /// After a GPU copy into a CPU-readable planar texture: both planes' readbacks are
    /// issued right behind it (the read-ahead of other formats), so a later Map only waits
    /// if the GPU is not there yet, and Map(DO_NOT_WAIT) can say so.
    fn planar_read_ahead(&self, t: &Texture2D, l: &planar::Layout) {
        if t.desc.CPUAccessFlags & D3D11_CPU_ACCESS_READ.0 as u32 == 0 || !self.executor() {
            return;
        }
        let Ok(mut ra) = self.ahead.lock() else {
            return;
        };
        ra.gpu_dirty.mark([(t.id, 0), (t.chroma, 0)]);
        if ra.off {
            return;
        }
        for (plane, id) in [(0usize, t.id), (1, t.chroma)] {
            let rg = plane_region(&t.desc, l, plane, id);
            if !self.ahead_region(&mut ra, (id, 0), &rg, false) {
                return;
            }
        }
    }

    /// Unmap of a planar texture: what the app wrote goes to both planes.
    pub(super) fn planar_unmap(&self, res: &ID3D11Resource, sub: u32) {
        let Some((t, l)) = planar_of(res) else { return };
        let mapped = self.maps.lock().ok().and_then(|mut maps| {
            let i = maps.iter().position(|m| m.id == t.id && m.sub == sub)?;
            Some(maps.swap_remove(i))
        });
        let Some(m) = mapped else { return };
        if m.ty == D3D11_MAP_READ {
            return;
        }
        self.drop_ahead(&[(t.id, 0), (t.chroma, 0)], true);
        let Ok(d) = t.data.lock() else { return };
        self.record(|r| {
            for (plane, id) in [(0usize, t.id), (1, t.chroma)] {
                let (start, rows) = if plane == 0 {
                    (0, l.luma_rows)
                } else {
                    (l.chroma_offset, l.chroma_rows)
                };
                let u = Upload {
                    src: &d[start..],
                    src_pitch: l.row_pitch,
                    row_bytes: l.row_bytes[plane],
                    rows,
                    block: 1,
                };
                r.update_volume(
                    id,
                    0,
                    None,
                    plane_extent(&t.desc, plane as u32),
                    &Volume::flat(u),
                );
            }
        });
    }
}

/// winemagic.drv's `magic_gpu_surface_check(surface, format, width, height)`: 0 the surface
/// can back the texture, 1 no such surface, 2 not of that format or size, 3 the texture
/// would extend past the surface's memory, ~0 the unix side cannot tell. None with an older
/// winemagic (the executor's asynchronous check remains).
type SurfaceCheckFn = unsafe extern "C" fn(u32, u32, u32, u32) -> u32;

fn winemagic_surface_check() -> Option<SurfaceCheckFn> {
    let p = winemagic_proc(s!("magic_gpu_surface_check"))?;
    // SAFETY: the signature is fixed by winemagic.drv.spec.
    Some(unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, SurfaceCheckFn>(p) })
}

/// vmmate-private, for the media layer (docs/designs/mfplat-rust.md 5.3): an NV12 (103) or
/// P010 (104) `ID3D11Texture2D` of `width` x `height` (even) on `device` over planes 0 and 1 of
/// IOSurface `surface` (its `IOSurfaceID` in this process's unix side, e.g. a VideoToolbox
/// pool buffer the caller keeps alive while the texture lives), without a copy. Usage
/// DEFAULT, shader-resource and render-target binds, no CPU access. E_NOTIMPL when the
/// executor cannot import (a consumer older than protocol 1.9, which includes the GPU
/// process, VMMATE_GPU_PROCESS=1: it advertises 1.3, and the mach-port transfer of surfaces
/// is not built yet); E_INVALIDARG for a bad format, size or device, and for a surface that
/// cannot back the texture: not there, not biplanar, of another element size (an NV12
/// surface as P010), or whose memory would not hold the texture. The size is bounded by
/// the surface's memory, not by its planes' reported size: per plane, its offset plus bytes
/// per row x rows within the allocation and a row of elements within bytes per row, so a
/// decoder's frame that reports its visible size (1920x1080) over rows allocated for the
/// coded size takes a coded-size texture (1920x1088); the texture's origin is the planes'
/// (0, 0). The surface is checked here through winemagic.drv (`magic_gpu_surface_check`,
/// synchronously) and again by the executor at import; with an older winemagic only the
/// executor's check runs, after the fact (a refused import is a counted executor error in
/// the engine log and a black texture). Pixel formats: NV12 over '420v' / '420f' surfaces,
/// P010 over 'x420' / 'xf20'.
///
/// S_OK always means `*out` is a non-null texture that owns the caller's use (see below);
/// on any other HRESULT `*out` is null and nothing was recorded. The export is undecorated
/// in both the x86_64 and the i686 DLL (`vmm_d3d_texture_from_surface`, no `@24`).
///
/// Lifetime and use count:
/// - The caller keeps the surface alive (its CVPixelBuffer) until the texture is released:
///   the executor finds the surface by its IOSurfaceID when it gets to the import, after
///   this call returns, and an ID freed before then could name another surface by then.
///   (The texture's Metal textures retain the surface from the import on.)
/// - Before this call the caller takes one use of the surface for it
///   (`IOSurfaceIncrementUseCount` on the unix side that hands the surface out). On S_OK
///   the texture owns that use: it is given back once the texture is gone and the GPU
///   finished the work that may read it (a CVPixelBuffer pool does not reuse a surface in
///   use, so a frame released with the texture is not overwritten under that work), or at
///   once if the executor refuses the import. On any failure HRESULT nothing was recorded
///   and the use stays the caller's to give back.
/// - On an executor that has stopped (a lost device) a recorded import is never reached:
///   its use stays taken until the process ends (the device is dead; nothing reads it).
/// - The use goes back after the work the executor committed; a GPU that never completes
///   it releases the use after a bounded wait (10 s, 5 s at teardown) rather than never.
///
/// # Safety
/// `device` is a live `ID3D11Device` of vmmate-d3d; `out` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn vmm_d3d_texture_from_surface(
    device: *mut c_void,
    surface: u32,
    format: u32,
    width: u32,
    height: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; cleared first, as D3D11 creation calls do.
    unsafe { *out = std::ptr::null_mut() };
    // SAFETY: per the contract (borrowed: no reference taken).
    let Some(dev) = (unsafe { ID3D11Device::from_raw_borrowed(&device) }) else {
        return E_INVALIDARG;
    };
    let bind = (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32;
    if !planar::is_planar(format)
        || !planar::desc_ok(format, width, height, 1, 1, 1, bind, 0)
        || width > 16384
        || height > 16384
    {
        return E_INVALIDARG;
    }
    let Ok((gpu, executor)) = device_gpu(dev) else {
        return E_INVALIDARG;
    };
    if !executor {
        return E_NOTIMPL;
    }
    // the surface checked now where the display driver can (it lives on the unix side):
    // a surface that is not there, not of this format, or whose memory would not hold the
    // texture fails here instead of making a black texture (the executor checks again)
    if let Some(check) = winemagic_surface_check() {
        // SAFETY: winemagic.drv export with this signature (winemagic.drv.spec).
        match unsafe { check(surface, format, width, height) } {
            0 | u32::MAX => {}
            _ => return E_INVALIDARG,
        }
    }
    // everything that can fail before the import is recorded: no failure HRESULT follows
    // a recorded import (it owns the caller's use)
    let Some(l) = planar::layout(format, width, height, 0) else {
        return E_INVALIDARG;
    };
    let Some((id, chroma)) =
        rec(&gpu, |r| r.import_surface(format, width, height, surface)).flatten()
    else {
        return E_NOTIMPL;
    };
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT(format as i32),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let t: ID3D11Texture2D = Texture2D::com(Arc::new(Texture2DData {
        device: WeakDev::new(dev),
        gpu: gpu.clone(),
        id,
        chroma,
        desc,
        pitch: l.row_pitch as u32,
        // no CPU access: the frame lives in the surface only
        data: Mutex::new(Vec::new()),
        backbuffer: AtomicBool::new(false),
        dxgi_usage: AtomicU32::new(0),
        private: Private::default(),
        gdi: Mutex::new(None),
        shared: None,
        km_held: AtomicBool::new(false),
        _mem: crate::retire2::Held::none(),
    }));
    // SAFETY: checked non-null; the reference goes to the caller.
    unsafe { *out = t.into_raw() };
    S_OK
}
