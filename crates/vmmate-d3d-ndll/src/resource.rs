//! Resource creation (W3b): CreateBuffer and CreateTexture1D/2D/3D from their 32-bit guest
//! arguments, in the call phases of design item 6. Validate reads the description and every byte of
//! initial data through [Guest] with no lock held (a fault is an AV tail with nothing created) and
//! probes the out pointer; decide and commit run under the device lock: the validity rules
//! (vmmate-d3d's resdesc, as today), the recorder's Create*, the object and its faces, then the
//! out pointer. The behaviour reference is com.rs's create_buffer, new_texture{,1d,3d}.

use vmmate_gpucmd::cmd::{self as gc, Box3};

use crate::call::{Res, Stop, hr};
use crate::device::{add_child, lock_of, parts};
use crate::format::{format_info, row_count, row_pitch};
use crate::guest::{Fault, Guest};
use crate::objects::{Buffer, Obj, Texture};
use crate::recorder::{Upload, Volume};
use crate::resdesc::{Buf, Tex};
use crate::table::{Handle, Kind, Table};

/// D3D11_RESOURCE_MISC flags native mode does not cover (design item 2: shared resources stay
/// i686-only; GDI-compatible surfaces need GetDC) and refuses with E_INVALIDARG.
pub const MISC_SHARED: u32 = 0x2;
pub const MISC_GDI_COMPATIBLE: u32 = 0x200;
pub const MISC_SHARED_KEYEDMUTEX: u32 = 0x100;
pub const MISC_SHARED_NTHANDLE: u32 = 0x800;
const MISC_UNCOVERED: u32 =
    MISC_SHARED | MISC_GDI_COMPATIBLE | MISC_SHARED_KEYEDMUTEX | MISC_SHARED_NTHANDLE;
const MISC_STRUCTURED: u32 = 0x40;
/// The most initial data one texture creation copies (D3D11's 2 GiB resource-size ceiling).
const MAX_INIT_BYTES: u64 = 1 << 31;

/// Log a refused creation once per reason (W4's census counts them).
fn refuse_once(what: &str) -> u32 {
    use std::sync::Mutex;
    static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let mut s = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !s.iter().any(|x| x == what) {
        s.push(what.to_string());
        eprintln!("vmmate-d3d-ndll: refused (native mode): {what}");
    }
    hr::E_INVALIDARG
}

/// One subresource's geometry (com.rs Shape/SubGeo).
#[derive(Clone, Copy, Debug)]
pub struct Shape {
    pub w: u32,
    pub h: u32,
    pub d: u32,
    pub mips: u32,
    pub array: u32,
    pub format: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct SubGeo {
    pub extent: Box3,
    pub row_bytes: usize,
    pub rows: usize,
    pub slices: usize,
    pub block: u32,
}

impl Shape {
    pub fn subresources(&self) -> u32 {
        self.mips.saturating_mul(self.array)
    }

    pub fn sub(&self, sub: u32) -> SubGeo {
        let mip = (sub % self.mips.max(1)).min(31);
        let (w, h, d) = (
            (self.w >> mip).max(1),
            (self.h >> mip).max(1),
            (self.d >> mip).max(1),
        );
        SubGeo {
            extent: Box3 {
                right: w,
                bottom: h,
                back: d,
                ..Default::default()
            },
            row_bytes: row_pitch(self.format, w) as usize,
            rows: row_count(self.format, h) as usize,
            slices: d as usize,
            block: format_info(self.format).1,
        }
    }
}

/// MipLevels with 0 (the full chain) resolved for the largest dimension.
pub fn mip_count(levels: u32, max_dim: u32) -> u32 {
    if levels != 0 {
        levels
    } else {
        32 - max_dim.max(1).leading_zeros()
    }
}

/// One subresource's initial data, copied out of the guest tightly packed.
pub struct Init {
    pub bytes: Vec<u8>,
    pub geo: SubGeo,
}

/// D3D11_SUBRESOURCE_DATA (i686: pSysMem, SysMemPitch, SysMemSlicePitch) for each subresource of
/// shape, in order, up to the first null pSysMem: each copied tight. Err: a fault, or E_INVALIDARG
/// when a pitch walks off the 32-bit space.
fn read_init(g: &impl Guest, init: u32, shape: &Shape) -> Result<Result<Vec<Init>, u32>, Fault> {
    let mut out = Vec::new();
    if init == 0 {
        return Ok(Ok(out));
    }
    let mut total = 0u64;
    for sub in 0..shape.subresources() {
        let Some(at) = sub.checked_mul(12).and_then(|o| init.checked_add(o)) else {
            return Ok(Err(hr::E_INVALIDARG));
        };
        let [src, pitch, slice_pitch] = g.read_words::<3>(at)?;
        if src == 0 {
            break;
        }
        let geo = shape.sub(sub);
        let pitch = if pitch == 0 {
            geo.row_bytes as u64
        } else {
            u64::from(pitch)
        };
        let slice_pitch = if slice_pitch == 0 {
            pitch * geo.rows as u64
        } else {
            u64::from(slice_pitch)
        };
        let last = (geo.slices as u64 - 1) * slice_pitch
            + (geo.rows as u64).saturating_sub(1) * pitch
            + geo.row_bytes as u64;
        if u64::from(src) + last > 1 << 32 {
            return Ok(Err(hr::E_INVALIDARG));
        }
        let tight = (geo.row_bytes as u64) * (geo.rows as u64) * (geo.slices as u64);
        total += tight;
        if total > MAX_INIT_BYTES {
            return Ok(Err(hr::E_INVALIDARG));
        }
        let mut bytes = vec![0u8; tight as usize];
        let mut o = 0;
        for z in 0..geo.slices as u64 {
            for y in 0..geo.rows as u64 {
                let a = u64::from(src) + z * slice_pitch + y * pitch;
                g.read(a as u32, &mut bytes[o..o + geo.row_bytes])?;
                o += geo.row_bytes;
            }
        }
        out.push(Init { bytes, geo });
    }
    Ok(Ok(out))
}

/// The first SUBRESOURCE_DATA's (data, bad_data) flags for resdesc (pSysMem non-null / null).
fn init_flags(g: &impl Guest, init: u32) -> Result<(bool, bool), Fault> {
    if init == 0 {
        return Ok((false, false));
    }
    let p = g.read_u32(init)?;
    Ok((p != 0, p == 0))
}

/// Probe an out pointer by writing 0 (M1: write watches and guard pages resolve before commit).
pub fn probe_out(g: &impl Guest, out: u32) -> Result<(), Fault> {
    if out != 0 {
        g.write_u32(out, 0)?;
    }
    Ok(())
}

/// The committed object's face into out (after commit a fault only loses the value, M1).
pub fn put_out(g: &impl Guest, out: u32, face: u32) {
    if out != 0 {
        let _ = g.write_u32(out, face);
    }
}

/// ID3D11Device::CreateBuffer(desc, init, out).
pub fn create_buffer(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    desc: u32,
    init: u32,
    out: u32,
) -> Res {
    if desc == 0 {
        probe_out(g, out)?;
        return Ok(hr::E_INVALIDARG);
    }
    let [size, usage, bind, cpu, misc, stride] = g.read_words::<6>(desc)?;
    let (data, bad_data) = init_flags(g, init)?;
    let check = Buf {
        size,
        usage,
        bind,
        cpu,
        misc,
        stride,
        data,
        bad_data,
    };
    if !crate::resdesc::buffer_ok(&check) {
        return Ok(hr::E_INVALIDARG);
    }
    let bytes = if data {
        let src = g.read_u32(init)?;
        if u64::from(src) + u64::from(size) > 1 << 32 {
            return Ok(hr::E_INVALIDARG);
        }
        let mut b = vec![0u8; size as usize];
        g.read(src, &mut b)?;
        Some(b)
    } else {
        None
    };
    probe_out(g, out)?;
    let Some(mut guard) = lock_of(t, dev)? else {
        return Ok(hr::E_INVALIDARG);
    };
    let Some((st, objs)) = parts(&mut guard) else {
        return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
    };
    if objs.kind(dev) != Some(Kind::Device) {
        return Ok(hr::E_INVALIDARG);
    }
    let mapped_default = crate::resdesc::default_buffer_cpu_ok(usage, bind, cpu);
    if !crate::resdesc::buffer_ok(&check)
        || (mapped_default && st.level < crate::device::level::L11_0)
    {
        return Ok(hr::E_INVALIDARG);
    }
    if misc & MISC_UNCOVERED != 0 {
        return Ok(refuse_once("CreateBuffer with a shared misc flag"));
    }
    if out == 0 {
        return Ok(hr::S_FALSE);
    }
    let stride = if misc & MISC_STRUCTURED == 0 {
        0
    } else {
        stride
    };
    let keep = crate::retire2::keeps_shadow(crate::retire2::on(), st.executor, usage, cpu, misc);
    let shadow = match (keep, &bytes) {
        (false, _) => Vec::new(),
        (true, Some(b)) => b.clone(),
        (true, None) => vec![0; size as usize],
    };
    let wire = gc::BufferDesc {
        size,
        bind_flags: bind,
        usage,
        cpu_access: cpu,
        misc_flags: misc,
        structure_stride: stride,
    };
    let Some(r) = st.recorder.as_mut() else {
        return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
    };
    let id = r.create_buffer(wire, bytes.as_deref());
    let desc = Buf { stride, ..check };
    let dynamic = crate::ctx::xfer::dynamic_for(&mut st.ctx.xfer, r, id, &desc);
    let obj = Obj::Buffer(Box::new(Buffer {
        id,
        desc,
        shadow,
        ctx: crate::ctx::ResState { dynamic },
    }));
    match add_child(g, &mut guard, Kind::Buffer, obj, id) {
        Ok((_, faces)) => {
            put_out(g, out, faces.first);
            Ok(hr::S_OK)
        }
        Err(e) => Ok(e),
    }
}

/// The decoded D3D11_TEXTURE{1,2,3}D_DESC (v1: *_DESC1, returning None for a non-UNDEFINED
/// TextureLayout).
fn tex_desc(g: &impl Guest, dims: u32, desc: u32, v1: bool) -> Result<Option<Tex>, Fault> {
    let t = match (dims, v1) {
        (1, _) => {
            let [w, mips, array, format, usage, bind, cpu, misc] = g.read_words::<8>(desc)?;
            Tex {
                dims,
                width: w,
                height: 1,
                depth: 1,
                mips,
                array,
                format,
                samples: 1,
                quality: 0,
                usage,
                bind,
                cpu,
                misc,
                ..Default::default()
            }
        }
        (2, false) => {
            let [
                w,
                h,
                mips,
                array,
                format,
                samples,
                quality,
                usage,
                bind,
                cpu,
                misc,
            ] = g.read_words::<11>(desc)?;
            Tex {
                dims,
                width: w,
                height: h,
                depth: 1,
                mips,
                array,
                format,
                samples,
                quality,
                usage,
                bind,
                cpu,
                misc,
                ..Default::default()
            }
        }
        (2, true) => {
            let [
                w,
                h,
                mips,
                array,
                format,
                samples,
                quality,
                usage,
                bind,
                cpu,
                misc,
                layout,
            ] = g.read_words::<12>(desc)?;
            if layout != 0 {
                return Ok(None);
            }
            Tex {
                dims,
                width: w,
                height: h,
                depth: 1,
                mips,
                array,
                format,
                samples,
                quality,
                usage,
                bind,
                cpu,
                misc,
                ..Default::default()
            }
        }
        (_, false) => {
            let [w, h, d, mips, format, usage, bind, cpu, misc] = g.read_words::<9>(desc)?;
            Tex {
                dims: 3,
                width: w,
                height: h,
                depth: d,
                mips,
                array: 1,
                format,
                samples: 1,
                quality: 0,
                usage,
                bind,
                cpu,
                misc,
                ..Default::default()
            }
        }
        (_, true) => {
            let [w, h, d, mips, format, usage, bind, cpu, misc, layout] =
                g.read_words::<10>(desc)?;
            if layout != 0 {
                return Ok(None);
            }
            Tex {
                dims: 3,
                width: w,
                height: h,
                depth: d,
                mips,
                array: 1,
                format,
                samples: 1,
                quality: 0,
                usage,
                bind,
                cpu,
                misc,
                ..Default::default()
            }
        }
    };
    Ok(Some(t))
}

/// ID3D11Device::CreateTexture1D/2D/3D(desc, init, out); dims 1, 2 or 3.
pub fn create_texture(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    dims: u32,
    desc: u32,
    init: u32,
    out: u32,
) -> Res {
    create_texture_core(t, g, dev, dims, false, desc, init, out)
}

/// ID3D11Device3::CreateTexture2D1/3D1(desc1, init, out): TextureLayout must be UNDEFINED (0),
/// then as CreateTexture2D/3D (com/dev11x.rs).
pub fn create_texture1(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    dims: u32,
    desc: u32,
    init: u32,
    out: u32,
) -> Res {
    create_texture_core(t, g, dev, dims, true, desc, init, out)
}

#[allow(
    clippy::too_many_arguments,
    reason = "create_texture's arguments plus the D3D11.3 flag"
)]
fn create_texture_core(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    dims: u32,
    v1: bool,
    desc: u32,
    init: u32,
    out: u32,
) -> Res {
    if desc == 0 {
        probe_out(g, out)?;
        return Ok(hr::E_INVALIDARG);
    }
    let Some(mut d) = tex_desc(g, dims, desc, v1)? else {
        probe_out(g, out)?;
        return Ok(hr::E_INVALIDARG);
    };
    (d.data, d.bad_data) = init_flags(g, init)?;
    let mapped_default = crate::resdesc::default_texture_cpu_ok(&d);
    let check = if mapped_default {
        Tex { cpu: 0, ..d }
    } else {
        d
    };
    if !crate::resdesc::texture_ok(&check) {
        probe_out(g, out)?;
        return Ok(hr::E_INVALIDARG);
    }
    let limit = match dims {
        1 | 2 => 16384,
        _ => 2048,
    };
    if d.width == 0 || d.height == 0 || d.depth == 0 || d.width.max(d.height).max(d.depth) > limit {
        probe_out(g, out)?;
        return Ok(hr::E_INVALIDARG);
    }
    if d.misc & MISC_UNCOVERED != 0 || crate::planar::is_planar(d.format) {
        probe_out(g, out)?;
        return Ok(refuse_once(
            "CreateTexture with a shared, GDI or planar description",
        ));
    }
    if out == 0 {
        if mapped_default {
            let Some(mut guard) = lock_of(t, dev)? else {
                return Ok(hr::E_INVALIDARG);
            };
            let Some((st, objs)) = parts(&mut guard) else {
                return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
            };
            if objs.kind(dev) != Some(Kind::Device)
                || !st.ctx.xfer.caps11_next
                || st.level < crate::device::level::L11_0
            {
                return Ok(hr::E_INVALIDARG);
            }
        }
        return Ok(hr::S_FALSE);
    }
    d.mips = mip_count(d.mips, d.width.max(d.height).max(d.depth));
    d.array = d.array.max(1);
    d.samples = d.samples.max(1);
    let shape = Shape {
        w: d.width,
        h: d.height,
        d: d.depth,
        mips: d.mips,
        array: d.array,
        format: d.format,
    };
    let inits = match read_init(g, init, &shape)? {
        Ok(i) => i,
        Err(e) => return Ok(e),
    };
    probe_out(g, out)?;
    let Some(mut guard) = lock_of(t, dev)? else {
        return Ok(hr::E_INVALIDARG);
    };
    let Some((st, objs)) = parts(&mut guard) else {
        return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
    };
    if objs.kind(dev) != Some(Kind::Device) {
        return Ok(hr::E_INVALIDARG);
    }
    if mapped_default && (!st.ctx.xfer.caps11_next || st.level < crate::device::level::L11_0) {
        return Ok(hr::E_INVALIDARG);
    }
    let g0 = shape.sub(0);
    let keep =
        crate::retire2::keeps_shadow(crate::retire2::on(), st.executor, d.usage, d.cpu, d.misc);
    let shadow = match (keep, inits.first()) {
        (false, _) => Vec::new(),
        (true, Some(i)) => i.bytes.clone(),
        (true, None) => vec![0; g0.row_bytes * g0.rows * g0.slices],
    };
    let format = crate::format::stored_format(d.format, crate::format::a8_as_r8());
    let Some(r) = st.recorder.as_mut() else {
        return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
    };
    let ups: Vec<(Upload<'_>, Box3)> = inits
        .iter()
        .map(|i| {
            (
                Upload {
                    src: &i.bytes,
                    src_pitch: i.geo.row_bytes,
                    row_bytes: i.geo.row_bytes,
                    rows: i.geo.rows,
                    block: i.geo.block,
                },
                i.geo.extent,
            )
        })
        .collect();
    let id = match dims {
        1 => r.create_texture1d(
            gc::Texture1DDesc {
                width: d.width,
                mip_levels: d.mips,
                array_size: d.array,
                format,
                usage: d.usage,
                bind_flags: d.bind,
                cpu_access: d.cpu,
                misc_flags: d.misc,
            },
            &ups,
        ),
        2 => r.create_texture2d(
            gc::Texture2DDesc {
                width: d.width,
                height: d.height,
                mip_levels: d.mips,
                array_size: d.array,
                format,
                sample_count: d.samples,
                sample_quality: d.quality,
                usage: d.usage,
                bind_flags: d.bind,
                cpu_access: d.cpu,
                misc_flags: d.misc,
            },
            &ups,
        ),
        _ => {
            let vols: Vec<(Volume<'_>, Box3)> = ups
                .iter()
                .zip(&inits)
                .map(|((u, e), i)| {
                    (
                        Volume {
                            slice: *u,
                            slices: i.geo.slices,
                            depth_pitch: i.geo.row_bytes * i.geo.rows,
                        },
                        *e,
                    )
                })
                .collect();
            r.create_texture3d(
                gc::Texture3DDesc {
                    width: d.width,
                    height: d.height,
                    depth: d.depth,
                    mip_levels: d.mips,
                    format,
                    usage: d.usage,
                    bind_flags: d.bind,
                    cpu_access: d.cpu,
                    misc_flags: d.misc,
                },
                &vols,
            )
        }
    };
    drop(ups);
    let kind = [Kind::Texture1D, Kind::Texture2D, Kind::Texture3D][dims as usize - 1];
    let obj = Obj::Texture(Box::new(Texture {
        id,
        desc: Tex {
            data: false,
            bad_data: false,
            ..d
        },
        pitch: g0.row_bytes as u32,
        backbuffer: false,
        shadow,
        ctx: Default::default(),
    }));
    match add_child(g, &mut guard, kind, obj, id) {
        Ok((_, faces)) => {
            put_out(g, out, faces.first);
            Ok(hr::S_OK)
        }
        Err(e) => Ok(e),
    }
}

/// ID3D11Buffer::GetDesc / ID3D11Texture{1,2,3}D::GetDesc into the guest's description.
pub fn get_desc(t: &Table, g: &impl Guest, h: Handle, out: u32) -> Result<(), Stop> {
    write_desc(t, g, h, false, out)
}

/// ID3D11Texture{2,3}D1::GetDesc1 into the guest's description (TextureLayout UNDEFINED = 0).
pub fn get_desc1(t: &Table, g: &impl Guest, h: Handle, out: u32) -> Result<(), Stop> {
    write_desc(t, g, h, true, out)
}

fn write_desc(t: &Table, g: &impl Guest, h: Handle, v1: bool, out: u32) -> Result<(), Stop> {
    if out == 0 {
        return Ok(());
    }
    let words: Vec<u32> = {
        let Some(mut guard) = lock_of(t, h)? else {
            return Ok(());
        };
        let objs = guard.objs();
        match objs.body(h) {
            Some((Kind::Buffer, b)) if !v1 => match &b.obj {
                Obj::Buffer(b) => {
                    let d = b.desc;
                    vec![d.size, d.usage, d.bind, d.cpu, d.misc, d.stride]
                }
                _ => return Ok(()),
            },
            Some((k, b)) => match &b.obj {
                Obj::Texture(x) => {
                    let d = x.desc;
                    match (k, v1) {
                        (Kind::Texture1D, false) => {
                            vec![
                                d.width, d.mips, d.array, d.format, d.usage, d.bind, d.cpu, d.misc,
                            ]
                        }
                        (Kind::Texture2D, false) => vec![
                            d.width, d.height, d.mips, d.array, d.format, d.samples, d.quality,
                            d.usage, d.bind, d.cpu, d.misc,
                        ],
                        (Kind::Texture2D, true) => vec![
                            d.width, d.height, d.mips, d.array, d.format, d.samples, d.quality,
                            d.usage, d.bind, d.cpu, d.misc, 0,
                        ],
                        (Kind::Texture3D, false) => vec![
                            d.width, d.height, d.depth, d.mips, d.format, d.usage, d.bind, d.cpu,
                            d.misc,
                        ],
                        (Kind::Texture3D, true) => vec![
                            d.width, d.height, d.depth, d.mips, d.format, d.usage, d.bind, d.cpu,
                            d.misc, 0,
                        ],
                        _ => return Ok(()),
                    }
                }
                _ => return Ok(()),
            },
            _ => return Ok(()),
        }
    };
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    g.write(out, &bytes)?;
    Ok(())
}

/// IDXGISurface::GetDesc(out): DXGI_SURFACE_DESC (20 bytes) for textures that expose the face
/// (Texture2D); null out is DXGI_ERROR_INVALID_CALL (com/retval_guards.rs).
pub fn dxgi_surface_get_desc(t: &Table, g: &impl Guest, h: Handle, out: u32) -> Res {
    if out == 0 {
        return Ok(hr::DXGI_ERROR_INVALID_CALL);
    }
    let words: [u32; 5] = {
        let Some(mut guard) = lock_of(t, h)? else {
            return Ok(hr::E_INVALIDARG);
        };
        let objs = guard.objs();
        match objs.body(h) {
            Some((Kind::Texture2D, b)) => match &b.obj {
                Obj::Texture(x) => [
                    x.desc.width,
                    x.desc.height,
                    x.desc.format,
                    x.desc.samples,
                    x.desc.quality,
                ],
                _ => return Ok(hr::E_INVALIDARG),
            },
            _ => return Ok(hr::E_INVALIDARG),
        }
    };
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    g.write(out, &bytes)?;
    Ok(hr::S_OK)
}

#[cfg(test)]
#[path = "resource_tests.rs"]
mod tests;
