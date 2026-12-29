//! Copies, updates, Map/Unmap and the read-ahead of the immediate context: a port of com.rs's
//! Context_Impl (11439-12663; the DeviceContext1/2 extras are [xfer_view]) over table handles,
//! making the same Recorder calls in the same order. com.rs's per-context state (maps, ReadAhead)
//! is the device's [Xfer] (one immediate context per device), keyed by recorder id as there, so
//! the read-ahead's eviction order is the same. Natively the device always has an executor (or the
//! stand-in), so com.rs's executor() is true here.
//!
//! Guest memory (A' item 9): a DYNAMIC buffer maps its region of the guest dynamic pool in place
//! ([xfer_mem::DynMem]); every other Map returns a block of the guest readback region that holds a
//! copy of the CPU shadow (or of com.rs's temporary for subresources other than 0), copied back at
//! Unmap before com.rs's upload. B5: where com.rs waits on the GPU before anything changes, the
//! native call decides under the lock and returns w.fence / w.room with nothing committed; where
//! the recorder only offers a blocking call (its synchronous readbacks), it still blocks.

#[path = "xfer_def.rs"]
pub mod xfer_def;
#[cfg(test)]
#[path = "xfer_def_tests.rs"]
mod xfer_def_tests;
#[path = "xfer_mem.rs"]
pub mod xfer_mem;
#[cfg(test)]
#[path = "xfer_tests.rs"]
mod xfer_tests;
#[path = "xfer_view.rs"]
pub mod xfer_view;

use std::ops::Range;

use vmmate_gpucmd::cmd as gc;

use self::xfer_mem::{DYN_MIN, DynMem, Region};
use super::call::Stop;
use super::world::World;
use crate::call::hr;
use crate::dynpool::Pool;
use crate::format::{format_info, row_count, row_pitch};
use crate::guest::Guest;
use crate::layout32::{Box3, Mapped as Mapped32};
use crate::objects::Obj;
use crate::recorder::{Mapping, Recorder, Region as Rg, Upload, Volume};
use crate::resdesc::{
    BIND_RTV, BIND_SO, BIND_UAV, Buf, CPU_READ, CPU_WRITE, MAP_READ, MAP_READ_WRITE, MAP_WRITE,
    MAP_WRITE_DISCARD, MAP_WRITE_NO_OVERWRITE, USAGE_DEFAULT, USAGE_DYNAMIC, USAGE_IMMUTABLE,
};
use crate::resource::{Shape, SubGeo};
use crate::table::{Handle, Kind, Objs};

/// D3D11_RESOURCE_DIMENSION.
pub const DIM_BUFFER: u32 = 1;
pub const DIM_TEX1D: u32 = 2;
pub const DIM_TEX2D: u32 = 3;
pub const DIM_TEX3D: u32 = 4;
/// D3D11_MAP_FLAG_DO_NOT_WAIT.
pub const MAP_DO_NOT_WAIT: u32 = 0x10_0000;
/// Read-ahead entries kept at most (each holds a subresource's worth of memory).
pub const READ_AHEAD_ENTRIES: usize = 32;
/// Larger subresources keep the synchronous readback at Map.
pub const READ_AHEAD_MAX: usize = 64 << 20;
/// D3D11_RESOURCE_MISC_GENERATE_MIPS.
const MISC_GENERATE_MIPS: u32 = 0x1;
/// D3D11_FORMAT_SUPPORT_MIP_AUTOGEN.
const SUPPORT_MIP_AUTOGEN: u32 = 0x2000;
/// Readback-region blocks are aligned to this (a cache line pair).
const BLOCK_ALIGN: u32 = 256;

/// Why a transfer call did not succeed: an HRESULT for the app, or a tail ([Stop]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fail {
    Hr(u32),
    Stop(Stop),
}

impl From<Stop> for Fail {
    fn from(s: Stop) -> Fail {
        Fail::Stop(s)
    }
}

/// Map(READ) without the stall (com.rs ReadAhead, protocol 1.5): a copy into a CPU-readable
/// subresource issues its readback right behind it, and the Map that follows only waits if the GPU
/// has not got there yet.
struct ReadAhead {
    /// VMMATE_D3D_READAHEAD=0 turns it off.
    off: bool,
    entries: crate::fasthash::FastMap<(u32, u32), Ahead>,
    /// Subresources (0 only) the GPU wrote since their last readback.
    gpu_dirty: crate::retire2::Dirty,
    /// Mappable default buffers written through UAVs or stream output: uav_writes at their last
    /// readback.
    uav_seen: crate::fasthash::FastMap<u32, u64>,
    /// Such a buffer's readback issued by a Map(DO_NOT_WAIT): the uav_writes it covers.
    issued: crate::fasthash::FastMap<u32, u64>,
    /// A default texture's readback issued by a Map(DO_NOT_WAIT): commands_recorded after it.
    tex_issued: crate::fasthash::FastMap<(u32, u32), u64>,
    clock: u64,
}

impl Default for ReadAhead {
    fn default() -> ReadAhead {
        ReadAhead {
            off: std::env::var("VMMATE_D3D_READAHEAD").is_ok_and(|v| v == "0"),
            entries: Default::default(),
            gpu_dirty: Default::default(),
            uav_seen: Default::default(),
            issued: Default::default(),
            tex_issued: Default::default(),
            clock: 0,
        }
    }
}

struct Ahead {
    /// Memory the GPU writes, tightly packed (host memory: Map copies out of it).
    mem: Mapping,
    /// The fence after which mem holds the subresource; 0: consumed (spare memory).
    fence: u64,
    row_bytes: usize,
    rows: usize,
    slices: usize,
    used: u64,
    _held: crate::retire2::Held,
}

/// One mapped subresource (com.rs Mapped), and the readback-region block the app sees it in.
struct Mapped {
    id: u32,
    sub: u32,
    ty: u32,
    temp: Option<Vec<u8>>,
    /// Map with a null pointer (MapOnDefaultTextures): (guest address, row pitch, depth pitch).
    cpu: Option<(u32, u32, u32)>,
    direct: bool,
    /// (guest address, bytes) in the readback region.
    block: Option<(u32, u32)>,
}

/// The transfer family's device state (DeviceCtx.xfer): the immediate context's maps and
/// read-ahead, the guest regions, the dynamic pool and the device facts the rules need.
pub struct Xfer {
    maps: Vec<Mapped>,
    ahead: ReadAhead,
    /// VMMATE_D3D_DYNPOOL's pool (W3b: this replaces DeviceState.pool).
    pub pool: Option<Pool>,
    pub dynpool: Region,
    pub readback: Region,
    /// D3D_FEATURE_LEVEL (copy_region_ok's format rules).
    pub level: u32,
    /// VMMATE_D3D11_CAPS=next (ClearView).
    pub caps11_next: bool,
}

impl Default for Xfer {
    fn default() -> Xfer {
        Xfer {
            maps: Vec::new(),
            ahead: ReadAhead::default(),
            pool: None,
            dynpool: Region::default(),
            readback: Region::default(),
            level: 0xb000,
            caps11_next: false,
        }
    }
}

impl std::fmt::Debug for Xfer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Xfer")
            .field("maps", &self.maps.len())
            .field("ahead", &self.ahead.entries.len())
            .field("pooled", &self.pool.is_some())
            .field("dynpool", &self.dynpool)
            .field("readback", &self.readback)
            .field("level", &self.level)
            .finish()
    }
}

impl Xfer {
    /// The probe's regions and the device's facts (W3b, at device creation). False when a region
    /// overlaps one already attached: that region stays unset (nothing maps from it, and retire
    /// detaches only what attached).
    ///
    /// # Safety
    /// dynpool and readback must be committed read/write memory at their host addresses for the
    /// life of the process (the executor reads the dynamic pool, and it and a replayed deferred
    /// Map write both through host pointers), used by nothing but this device.
    pub unsafe fn attach(
        &mut self,
        dynpool: Region,
        readback: Region,
        level: u32,
        caps11_next: bool,
    ) -> bool {
        let (dyn_ok, readback_ok) = (xfer_mem::attach(dynpool), xfer_mem::attach(readback));
        self.dynpool = if dyn_ok { dynpool } else { Region::default() };
        self.readback = if readback_ok {
            readback
        } else {
            Region::default()
        };
        self.level = level;
        self.caps11_next = caps11_next;
        self.pool = crate::dynpool::enabled().then(Pool::default);
        dyn_ok && readback_ok
    }

    /// The device is destroyed (com.rs Context::drop and DynPool::drop): memory the GPU may
    /// still write goes to the recorder, freed after its fence.
    pub fn retire(&mut self, r: &mut Recorder) {
        for (_, a) in std::mem::take(&mut self.ahead.entries) {
            r.retire_memory(a.mem);
        }
        for m in std::mem::take(&mut self.maps) {
            if let Some((a, n)) = m.block {
                xfer_mem::free(a, n);
            }
        }
        if let Some(mut pool) = self.pool.take() {
            for m in pool.drain() {
                r.retire_memory(m);
            }
        }
        xfer_mem::detach(std::mem::take(&mut self.dynpool));
        xfer_mem::detach(std::mem::take(&mut self.readback));
    }
}

/// A resource's transfer state (the table keeps one per Buffer and Texture as .ctx).
#[derive(Debug, Default)]
pub struct ResState {
    /// A DYNAMIC buffer mapped in place ([dynamic_for]).
    pub dynamic: Option<DynMem>,
}

impl ResState {
    /// The resource's Destroy is recorded (W3b's destroy path): its dynamic regions go back.
    pub fn retire(&mut self, x: &mut Xfer, r: &mut Recorder) {
        if let Some(mut dm) = self.dynamic.take() {
            dm.retire(r, x.pool.as_mut());
        }
    }
}

/// CreateBuffer's DynMem (com.rs create_buffer): dynamic, CPU-written buffers of at least a page,
/// when the executor takes BufferMemory and the buffer is not an inline constant buffer.
pub fn dynamic_for(x: &mut Xfer, r: &Recorder, id: u32, desc: &Buf) -> Option<DynMem> {
    debug_assert!(
        !r.is_dyncb(id),
        "ndll provider must not register dyncb entries"
    );
    let in_place = r.supports_buffer_memory() && !r.is_inline(id);
    (in_place && desc.usage == USAGE_DYNAMIC && desc.cpu & CPU_WRITE != 0 && desc.size >= DYN_MIN)
        .then(|| {
            let len = (desc.size as usize).next_multiple_of(gc::BUFFER_MEMORY_ALIGN as usize);
            DynMem::new(id, len, x.pool.as_mut())
        })
}

/// What copies and maps need to know about a resource (com.rs ResInfo; planar textures are not
/// native, so there is no chroma).
#[derive(Clone, Copy, Debug)]
pub struct ResInfo {
    pub id: u32,
    pub dim: u32,
    pub format: u32,
    pub samples: u32,
    pub mips: u32,
    pub slices: u32,
    pub cpu_read: bool,
    pub mappable: bool,
    pub shape: Option<Shape>,
    pub bind: u32,
    pub misc: u32,
    pub byte_width: u32,
    pub stride: u32,
    pub usage: u32,
    pub cpu: u32,
    pub backbuffer: bool,
}

/// com.rs resource_info: id 0 and dimension 0 for anything but a live resource.
pub fn resource_info(objs: &Objs<'_>, h: Option<Handle>) -> ResInfo {
    let mut i = ResInfo {
        id: 0,
        dim: 0,
        format: 0,
        samples: 1,
        mips: 1,
        slices: 1,
        cpu_read: false,
        mappable: false,
        shape: None,
        bind: 0,
        misc: 0,
        byte_width: 0,
        stride: 0,
        usage: 0,
        cpu: 0,
        backbuffer: false,
    };
    let Some(h) = h else { return i };
    let Some(k) = objs.kind(h) else { return i };
    match objs.get(h, k) {
        Some(Obj::Buffer(b)) => {
            let d = &b.desc;
            i.id = b.id;
            i.dim = DIM_BUFFER;
            i.cpu_read = d.cpu & CPU_READ != 0;
            i.mappable = d.cpu != 0;
            i.bind = d.bind;
            i.misc = d.misc;
            i.byte_width = d.size;
            i.stride = d.stride;
            i.usage = d.usage;
            i.cpu = d.cpu;
        }
        Some(Obj::Texture(t)) => {
            let d = &t.desc;
            let (dim, h, depth, array) = match d.dims {
                1 => (DIM_TEX1D, 1, 1, d.array.max(1)),
                3 => (DIM_TEX3D, d.height, d.depth, 1),
                _ => (DIM_TEX2D, d.height, 1, d.array.max(1)),
            };
            i = ResInfo {
                id: t.id,
                dim,
                format: d.format,
                samples: if dim == DIM_TEX2D {
                    d.samples.max(1)
                } else {
                    1
                },
                mips: d.mips,
                slices: if dim == DIM_TEX3D { d.depth } else { d.array },
                cpu_read: d.cpu & CPU_READ != 0,
                mappable: d.cpu != 0,
                shape: Some(Shape {
                    w: d.width,
                    h,
                    d: depth,
                    mips: d.mips.max(1),
                    array,
                    format: d.format,
                }),
                bind: d.bind,
                misc: d.misc,
                usage: d.usage,
                cpu: d.cpu,
                backbuffer: t.backbuffer,
                ..i
            };
        }
        _ => {}
    }
    i
}

/// A default texture with CPU access (MapOnDefaultTextures).
pub fn default_texture(i: &ResInfo) -> bool {
    i.usage == USAGE_DEFAULT && i.dim != DIM_BUFFER && i.shape.is_some() && i.mappable
}

/// The CPU shadow (subresource 0) of h: (data, row pitch, width bytes, rows per slice); 3D shadows
/// hold depth such slices back to back (com.rs with_resource).
pub fn with_shadow<R>(
    objs: &mut Objs<'_>,
    h: Handle,
    f: impl FnOnce(&mut Vec<u8>, usize, usize, usize) -> R,
) -> Option<R> {
    let k = objs.kind(h)?;
    match objs.get_mut(h, k)? {
        Obj::Buffer(b) => {
            let n = b.desc.size as usize;
            Some(f(&mut b.shadow, n, n, 1))
        }
        Obj::Texture(t) if t.desc.dims == 1 => {
            let n = t.shadow.len();
            Some(f(&mut t.shadow, n, n, 1))
        }
        Obj::Texture(t) => {
            let p = t.pitch as usize;
            let rows = row_count(t.desc.format, t.desc.height) as usize;
            Some(f(&mut t.shadow, p, p, rows))
        }
        _ => None,
    }
}

fn shadow_copy(objs: &mut Objs<'_>, h: Handle) -> Option<Vec<u8>> {
    with_shadow(objs, h, |d, _, _, _| d.clone())
}

fn region_of(id: u32, sub: u32, g: &SubGeo) -> Rg {
    Rg {
        resource: id,
        subresource: sub,
        extent: g.extent,
        row_bytes: g.row_bytes,
        rows: g.rows,
        slices: g.slices,
        block: g.block,
    }
}

fn buffer_region(id: u32, w: u32) -> Rg {
    Rg {
        resource: id,
        subresource: 0,
        extent: gc::Box3 {
            right: w,
            bottom: 1,
            back: 1,
            ..Default::default()
        },
        row_bytes: w as usize,
        rows: 1,
        slices: 1,
        block: 1,
    }
}

pub fn wire_box(b: &Box3) -> gc::Box3 {
    gc::Box3 {
        left: b.left,
        top: b.top,
        front: b.front,
        right: b.right,
        bottom: b.bottom,
        back: b.back,
    }
}

/// Byte offset of texel column x (a multiple of the block width) in a row of f.
fn x_offset(f: u32, x: u32) -> usize {
    let (bytes, block) = format_info(f);
    (x / block.max(1)) as usize * bytes as usize
}

fn is_read(ty: u32) -> bool {
    matches!(ty, MAP_READ | MAP_READ_WRITE)
}

// ---- the read-ahead

/// A GPU command wrote mappable default buffer b (CopyStructureCount, ClearView): its next Map
/// reads it back (com.rs gpu_wrote_default_buffer).
pub fn gpu_wrote_default_buffer(w: &mut World<'_>, b: Handle) {
    let i = resource_info(&w.objs, Some(b));
    wrote_default_buffer(w, &i);
}

fn wrote_default_buffer(w: &mut World<'_>, info: &ResInfo) {
    if info.usage != USAGE_DEFAULT || info.dim != DIM_BUFFER || !info.mappable {
        return;
    }
    let ra = &mut w.dev.xfer.ahead;
    ra.gpu_dirty.mark([(info.id, 0)]);
    ra.issued.remove(&info.id);
}

/// VMMATE_D3D11_RETIRE2: a copy into mappable dst's subresource 0 came from a source without a CPU
/// shadow (bytes: the source's shadow), so dst's next Map(WRITE) reads it back.
fn copied_without_shadow(w: &mut World<'_>, dst: &ResInfo, bytes: &[u8]) {
    if !bytes.is_empty() || !crate::retire2::on() {
        return;
    }
    w.dev.xfer.ahead.gpu_dirty.mark([(dst.id, 0)]);
}

/// After a copy into res: issues the readback of each of subs that is CPU-readable; a mappable
/// default buffer is marked GPU-written instead.
fn read_ahead(w: &mut World<'_>, res: Handle, subs: Range<u32>) {
    let info = resource_info(&w.objs, Some(res));
    if info.usage == USAGE_DEFAULT && info.dim == DIM_BUFFER {
        return wrote_default_buffer(w, &info);
    }
    if !info.cpu_read {
        return;
    }
    let ra = &mut w.dev.xfer.ahead;
    ra.gpu_dirty.mark(subs.clone().map(|s| (info.id, s)));
    if ra.off {
        return;
    }
    for sub in subs {
        let (rg, buffer) = match info.shape {
            Some(shape) => {
                if sub >= shape.subresources() {
                    return;
                }
                (region_of(info.id, sub, &shape.sub(sub)), false)
            }
            None if info.dim == DIM_BUFFER => (buffer_region(info.id, info.byte_width), true),
            None => return,
        };
        if !ahead_region(w, (info.id, sub), &rg, buffer) {
            return;
        }
    }
}

/// Zeroed memory of at least len bytes at the alignment ReadbackMemory's decoder requires (com.rs
/// gets it from VirtualAlloc; Mapping::host aligns to 4 KiB only, so the drain drops the command).
fn ahead_memory(len: usize) -> Option<Mapping> {
    const ALIGN: usize = gc::BUFFER_MEMORY_ALIGN as usize;
    unsafe fn free(p: *mut u8, len: usize) {
        // SAFETY: p came from alloc_zeroed in ahead_memory with this layout.
        unsafe {
            std::alloc::dealloc(p, std::alloc::Layout::from_size_align_unchecked(len, ALIGN))
        };
    }
    let len = len.checked_next_multiple_of(ALIGN)?.max(ALIGN);
    let layout = std::alloc::Layout::from_size_align(len, ALIGN).ok()?;
    // SAFETY: nonzero size.
    let p = unsafe { std::alloc::alloc_zeroed(layout) };
    // SAFETY: p holds len zeroed bytes, released by free with the same layout.
    (!p.is_null()).then(|| unsafe { Mapping::from_raw(p, len, free) })
}

/// Issues the readback of rg ahead into memory of its own, as entry key. False: the executor has
/// no read-ahead (protocol < 1.5).
fn ahead_region(w: &mut World<'_>, key: (u32, u32), rg: &Rg, buffer: bool) -> bool {
    let need = rg
        .row_bytes
        .saturating_mul(rg.rows)
        .saturating_mul(rg.slices);
    if need == 0 || need > READ_AHEAD_MAX {
        return true;
    }
    let ra = &mut w.dev.xfer.ahead;
    ra.clock += 1;
    let clock = ra.clock;
    let old = ra.entries.remove(&key);
    let done = w.rec.completed_fence();
    let (mem, stale) = match old {
        Some(a) if a.mem.len() >= need && a.fence <= done => (Some(a.mem), None),
        Some(a) => (None, Some(a.mem)),
        None => (None, None),
    };
    let mem = match mem {
        Some(m) => m,
        None => match ahead_memory(need) {
            Some(m) => m,
            None => {
                if let Some(m) = stale {
                    w.rec.retire_memory(m);
                }
                return true;
            }
        },
    };
    if let Some(m) = stale {
        w.rec.retire_memory(m);
    }
    let Some(fence) = w.rec.readback_ahead(rg, buffer, &mem) else {
        return false;
    };
    let held = crate::retire2::Held::new(&[(crate::retire2::Kind::Ahead, mem.len() as u64)]);
    let ra = &mut w.dev.xfer.ahead;
    ra.entries.insert(
        key,
        Ahead {
            mem,
            fence,
            row_bytes: rg.row_bytes,
            rows: rg.rows,
            slices: rg.slices,
            used: clock,
            _held: held,
        },
    );
    let retire2 = crate::retire2::on();
    let mut gone = Vec::new();
    while crate::retire2::ahead_evict(
        retire2,
        ra.entries.len(),
        ra.entries.values().map(|a| a.mem.len()).sum(),
        READ_AHEAD_ENTRIES,
    ) && let Some(&k) = ra
        .entries
        .iter()
        .filter(|(k, _)| **k != key)
        .min_by_key(|(_, a)| a.used)
        .map(|(k, _)| k)
        && let Some(a) = ra.entries.remove(&k)
    {
        gone.push(a.mem);
        if !retire2 {
            break;
        }
    }
    for m in gone {
        w.rec.retire_memory(m);
    }
    true
}

/// The app wrote keys from the CPU (Unmap after a write map, or UpdateSubresource): readbacks
/// issued ahead for them are dropped. uploaded: the shadow was just uploaded whole (Unmap).
fn drop_ahead(w: &mut World<'_>, keys: &[(u32, u32)], uploaded: bool) {
    let ra = &mut w.dev.xfer.ahead;
    let mut gone = Vec::new();
    for k in keys {
        if uploaded {
            ra.gpu_dirty.clean(*k);
        }
        if let Some(a) = ra.entries.remove(k) {
            gone.push(a.mem);
        }
    }
    for m in gone {
        w.rec.retire_memory(m);
    }
}

/// Whether the readback issued ahead for key is done: None when none is pending.
pub fn ahead_ready(w: &mut World<'_>, key: (u32, u32)) -> Option<bool> {
    let fence = w
        .dev
        .xfer
        .ahead
        .entries
        .get(&key)
        .filter(|a| a.fence != 0)?
        .fence;
    Some(w.rec.poll_completed(fence))
}

/// Map(READ) of a subresource whose readback was issued ahead (com.rs take_ahead): Ok(true) when
/// it is there (the entry is consumed: copy it with [copy_ahead]); Ok(false): nothing issued
/// ahead. no_wait: WAS_STILL_DRAWING while the GPU is not there yet; without it a fence wait (the
/// caller decided it before changing anything, see [map_with]).
fn take_ahead(w: &mut World<'_>, id: u32, sub: u32, no_wait: bool) -> Result<bool, Fail> {
    let Some(fence) = w
        .dev
        .xfer
        .ahead
        .entries
        .get(&(id, sub))
        .filter(|a| a.fence != 0)
        .map(|a| a.fence)
    else {
        return Ok(false);
    };
    if !w.rec.poll_completed(fence) {
        // the readback may never come: the slow way, whose waits end at once
        if w.rec.gpu_removed() {
            return if no_wait {
                Err(Fail::Hr(hr::DXGI_ERROR_DEVICE_REMOVED))
            } else {
                Ok(false)
            };
        }
        if no_wait {
            return Err(Fail::Hr(hr::DXGI_ERROR_WAS_STILL_DRAWING));
        }
        return Err(Fail::Stop(w.fence(fence)));
    }
    if let Some(a) = w.dev.xfer.ahead.entries.get_mut(&(id, sub)) {
        a.fence = 0;
    }
    Ok(true)
}

/// Copies entry key's bytes into d (rows pitch apart, slices slice apart).
fn copy_ahead(x: &Xfer, key: (u32, u32), d: &mut [u8], pitch: usize, slice: usize) {
    let Some(a) = x.ahead.entries.get(&key) else {
        return;
    };
    let (row, rows, slices) = (a.row_bytes, a.rows, a.slices);
    let src = &a.mem.as_slice()[..row * rows * slices];
    for z in 0..slices {
        for r in 0..rows {
            let s = (z * rows + r) * row;
            let o = z * slice + r * pitch;
            if let (Some(out), Some(from)) = (d.get_mut(o..o + row), src.get(s..s + row)) {
                out.copy_from_slice(from);
            }
        }
    }
}

/// Copies entry key into res's shadow.
fn ahead_into_shadow(w: &mut World<'_>, res: Handle, key: (u32, u32)) {
    let x = &w.dev.xfer;
    with_shadow(&mut w.objs, res, |d, pitch, _, rows| {
        copy_ahead(x, key, d, pitch, pitch * rows)
    });
}

// ---- copies

/// D3D11's copy rules: same resource kind, a writable destination, compatible formats.
fn copy_ok(level: u32, d: &ResInfo, s: &ResInfo) -> bool {
    d.dim == s.dim && copy_region_ok(level, d, s)
}

/// CopySubresourceRegion also copies between textures of different dimensions; buffers only to
/// buffers.
fn copy_region_ok(level: u32, d: &ResInfo, s: &ResInfo) -> bool {
    let buffer = |i: &ResInfo| i.dim == DIM_BUFFER;
    buffer(d) == buffer(s)
        && d.usage != USAGE_IMMUTABLE
        && d.samples == s.samples
        && (d.dim == DIM_BUFFER || crate::resdesc::copy_formats_ok(s.format, d.format, level))
}

/// Whether CopySubresourceRegion's box b is a nonempty box inside subresource sub of the source.
pub fn box_in_source(si: &ResInfo, sub: u32, b: &Box3) -> bool {
    if b.left >= b.right || b.top >= b.bottom || b.front >= b.back {
        return false;
    }
    if si.dim == DIM_BUFFER {
        return b.right <= si.byte_width && b.bottom == 1 && b.back == 1;
    }
    let Some(shape) = si.shape else {
        return true;
    };
    if sub >= shape.subresources() {
        return false;
    }
    let g = shape.sub(sub);
    let block = g.block.max(1);
    let up = |v: u32| v.div_ceil(block) * block;
    b.right <= up(g.extent.right) && b.bottom <= up(g.extent.bottom) && b.back <= g.extent.back
}

/// Box b lies inside extent, rounded up to whole blocks (com.rs box_within).
pub fn box_within(b: &Box3, extent: &gc::Box3, block: u32, three_d: bool) -> bool {
    let blk = block.max(1);
    b.right <= extent.right.next_multiple_of(blk)
        && b.bottom <= extent.bottom.next_multiple_of(blk)
        && (!three_d || b.back <= extent.back)
}

pub fn copy_resource(w: &mut World<'_>, dst: Option<Handle>, src: Option<Handle>) {
    let (Some(dst), Some(src)) = (dst, src) else {
        return;
    };
    let (di, si) = (
        resource_info(&w.objs, Some(dst)),
        resource_info(&w.objs, Some(src)),
    );
    if !copy_ok(w.dev.xfer.level, &di, &si) {
        return;
    }
    w.rec.copy_resource(di.id, si.id);
    let default_tex = default_texture(&di);
    if (di.cpu_read || di.mappable) && !default_tex {
        let subs = di.shape.map_or(1, |s| s.subresources());
        read_ahead(w, dst, 0..subs);
    }
    if !di.mappable || default_tex {
        return;
    }
    let Some(bytes) = shadow_copy(&mut w.objs, src) else {
        return;
    };
    copied_without_shadow(w, &di, &bytes);
    with_shadow(&mut w.objs, dst, |d, _, _, _| {
        let n = d.len().min(bytes.len());
        d[..n].copy_from_slice(&bytes[..n]);
    });
}

#[allow(
    clippy::too_many_arguments,
    reason = "mirrors CopySubresourceRegion's parameter list"
)]
pub fn copy_subresource_region(
    w: &mut World<'_>,
    dst: Option<Handle>,
    ds: u32,
    x: u32,
    y: u32,
    z: u32,
    src: Option<Handle>,
    ss: u32,
    bx: Option<Box3>,
) {
    let (Some(dst), Some(src)) = (dst, src) else {
        return;
    };
    let src_box = bx.as_ref().map(wire_box);
    let (di, si) = (
        resource_info(&w.objs, Some(dst)),
        resource_info(&w.objs, Some(src)),
    );
    if !copy_region_ok(w.dev.xfer.level, &di, &si) {
        return;
    }
    if let Some(b) = &bx
        && !box_in_source(&si, ss, b)
    {
        return;
    }
    w.rec
        .copy_subresource_region(di.id, ds, [x, y, z], si.id, ss, src_box);
    let default_tex = default_texture(&di);
    if (di.cpu_read || di.mappable) && !default_tex {
        read_ahead(w, dst, ds..ds.saturating_add(1));
    }
    if ds != 0 || ss != 0 || !di.mappable || default_tex {
        return;
    }
    let tex2d = |h| w.objs.kind(h) == Some(Kind::Texture2D);
    if !(tex2d(src) && tex2d(dst)) {
        if di.dim != DIM_BUFFER {
            return;
        }
        let Some(bytes) = shadow_copy(&mut w.objs, src) else {
            return;
        };
        copied_without_shadow(w, &di, &bytes);
        let (l, r) = bx.map_or((0, bytes.len()), |b| (b.left as usize, b.right as usize));
        let l = l.min(bytes.len());
        with_shadow(&mut w.objs, dst, |d, _, _, _| {
            let x = (x as usize).min(d.len());
            let n = r
                .saturating_sub(l)
                .min(d.len().saturating_sub(x))
                .min(bytes.len() - l);
            d[x..x + n].copy_from_slice(&bytes[l..l + n]);
        });
        return;
    }
    let (Some(Obj::Texture(s)), Some(Obj::Texture(d))) = (
        w.objs.get(src, Kind::Texture2D),
        w.objs.get(dst, Kind::Texture2D),
    ) else {
        return;
    };
    let bpp = format_info(s.desc.format).0 as usize;
    let b = bx.unwrap_or(Box3 {
        left: 0,
        top: 0,
        front: 0,
        right: s.desc.width,
        bottom: s.desc.height,
        back: 1,
    });
    let (s_pitch, d_pitch, d_width) = (s.pitch as usize, d.pitch as usize, d.desc.width);
    let src_data = s.shadow.clone();
    copied_without_shadow(w, &di, &src_data);
    let Some(Obj::Texture(d)) = w.objs.get_mut(dst, Kind::Texture2D) else {
        return;
    };
    let out = &mut d.shadow;
    for row in 0..b.bottom.saturating_sub(b.top) as usize {
        let sy = b.top as usize + row;
        let dy = y as usize + row;
        let n =
            (b.right.saturating_sub(b.left) as usize).min(d_width.saturating_sub(x) as usize) * bpp;
        let so = sy * s_pitch + b.left as usize * bpp;
        let dof = dy * d_pitch + x as usize * bpp;
        if so + n <= src_data.len() && dof + n <= out.len() {
            out[dof..dof + n].copy_from_slice(&src_data[so..so + n]);
        }
    }
}

pub fn resolve_subresource(
    w: &mut World<'_>,
    dst: Option<Handle>,
    ds: u32,
    src: Option<Handle>,
    ss: u32,
    format: u32,
) {
    let (Some(dst), Some(src)) = (dst, src) else {
        return;
    };
    let di = resource_info(&w.objs, Some(dst));
    let s = resource_info(&w.objs, Some(src)).id;
    w.rec.resolve_subresource(di.id, ds, s, ss, format);
    let default_tex = default_texture(&di);
    if di.cpu_read && !default_tex {
        read_ahead(w, dst, ds..ds.saturating_add(1));
    }
    if ds != 0 || ss != 0 || !di.mappable || default_tex {
        return;
    }
    let Some(bytes) = shadow_copy(&mut w.objs, src) else {
        return;
    };
    with_shadow(&mut w.objs, dst, |d, _, _, _| {
        let n = d.len().min(bytes.len());
        d[..n].copy_from_slice(&bytes[..n]);
    });
}

/// GenerateMips: only for resources created with MISC_GENERATE_MIPS viewed in a format that
/// supports it.
pub fn generate_mips(w: &mut World<'_>, view: Option<Handle>) {
    let Some(srv) = w.view(view, Kind::Srv) else {
        return;
    };
    let (id, format, res) = (srv.id, srv.view.format, srv.resource);
    let autogen = crate::format::format_support(format) & SUPPORT_MIP_AUTOGEN != 0;
    if resource_info(&w.objs, Some(res)).misc & MISC_GENERATE_MIPS == 0 || !autogen {
        return;
    }
    w.rec.generate_mips(id);
}

// ---- UpdateSubresource

/// What UpdateSubresource reads of the app's data and how (com.rs update_subresource's geometry,
/// app_volume's length): None when the call updates nothing (an invalid subresource or box, an
/// empty box, a size past the 32-bit space).
#[derive(Clone, Copy, Debug)]
pub enum UpdatePlan {
    /// A texture subresource: rows of row_bytes, pitch apart, slices slice_pitch apart.
    Texture {
        geo: SubGeo,
        row_bytes: usize,
        rows: usize,
        slices: usize,
        pitch: usize,
        slice_pitch: usize,
        len: u32,
    },
    /// A buffer's bytes l..r.
    Buffer { l: u32, r: u32 },
}

impl UpdatePlan {
    /// The bytes copied from the app (never 0: an empty update has no plan).
    #[allow(clippy::len_without_is_empty, reason = "a plan is never empty")]
    pub fn len(&self) -> u32 {
        match *self {
            UpdatePlan::Texture { len, .. } => len,
            UpdatePlan::Buffer { l, r } => r - l,
        }
    }
}

/// com.rs update_subresource up to app_volume, in checked u32 arithmetic.
pub fn update_plan(
    info: &ResInfo,
    sub: u32,
    b: Option<&Box3>,
    src_pitch: u32,
    src_depth_pitch: u32,
) -> Option<UpdatePlan> {
    let Some(shape) = info.shape else {
        if info.dim != DIM_BUFFER {
            return None;
        }
        let size = info.byte_width;
        let (l, r) = b.map_or((0, size), |b| (b.left, b.right.min(size)));
        return (l < r).then_some(UpdatePlan::Buffer { l, r });
    };
    if sub >= shape.subresources() {
        return None;
    }
    let g = shape.sub(sub);
    let f = shape.format;
    let three_d = info.dim == DIM_TEX3D;
    if b.is_some_and(|b| !box_within(b, &g.extent, g.block, three_d)) {
        return None;
    }
    let (row_bytes, rows, slices) = match b {
        Some(b) => (
            row_pitch(f, b.right.saturating_sub(b.left)),
            row_count(f, b.bottom.saturating_sub(b.top)),
            if three_d {
                b.back.saturating_sub(b.front)
            } else {
                1
            },
        ),
        None => (
            u32::try_from(g.row_bytes).ok()?,
            u32::try_from(g.rows).ok()?,
            u32::try_from(g.slices).ok()?,
        ),
    };
    if row_bytes == 0 || rows == 0 || slices == 0 {
        return None;
    }
    let pitch = if src_pitch == 0 { row_bytes } else { src_pitch };
    let slice_pitch = if src_depth_pitch == 0 {
        pitch.checked_mul(rows)?
    } else {
        src_depth_pitch
    };
    let len = (slices - 1)
        .checked_mul(slice_pitch)?
        .checked_add((rows - 1).checked_mul(pitch)?)?
        .checked_add(row_bytes)?;
    Some(UpdatePlan::Texture {
        geo: SubGeo {
            row_bytes: row_bytes as usize,
            ..g
        },
        row_bytes: row_bytes as usize,
        rows: rows as usize,
        slices: slices as usize,
        pitch: pitch as usize,
        slice_pitch: slice_pitch as usize,
        len,
    })
}

/// The plan of UpdateSubresource on dst (validate's first look, under the lock).
pub fn update_plan_of(
    w: &World<'_>,
    dst: Handle,
    sub: u32,
    b: Option<&Box3>,
    pitch: u32,
    depth: u32,
) -> Option<UpdatePlan> {
    update_plan(&resource_info(&w.objs, Some(dst)), sub, b, pitch, depth)
}

/// com/deferred.rs update_len (what a deferred context copies at record time), in checked u32
/// arithmetic (None: past the 32-bit space; the i686 front's usize wraps there).
pub fn deferred_update_len(
    info: &ResInfo,
    sub: u32,
    b: Option<&Box3>,
    row: u32,
    depth: u32,
) -> Option<u32> {
    if info.dim == DIM_BUFFER {
        return Some(b.map_or(info.byte_width, |b| b.right.saturating_sub(b.left)));
    }
    let Some(shape) = info.shape else {
        return Some(0);
    };
    let g = shape.sub(sub);
    let block = g.block.max(1);
    let (h, d) = match b {
        Some(b) => (
            b.bottom.saturating_sub(b.top).div_ceil(block),
            b.back.saturating_sub(b.front),
        ),
        None => (u32::try_from(g.rows).ok()?, u32::try_from(g.slices).ok()?),
    };
    if h == 0 || d == 0 {
        return Some(0);
    }
    let last_row = match b {
        Some(b) => row_pitch(info.format, b.right.saturating_sub(b.left)),
        None => u32::try_from(g.row_bytes).ok()?,
    };
    (d - 1)
        .checked_mul(depth)?
        .checked_add((h - 1).checked_mul(row)?)?
        .checked_add(last_row)
}

/// B5: heap room for need bytes, decided before anything changes (Recorder::heap_ticket, which
/// is live under VMMATE_RING_SPACE_WAIT; without it the recorder's own locked wait remains).
fn heap_room(w: &mut World<'_>, need: u64) -> Result<(), Stop> {
    match w.rec.heap_ticket(need, true) {
        Some(t) => Err(w.room(t.value())),
        None => Ok(()),
    }
}

/// UpdateSubresource (com.rs update_subresource) with src: the plan's bytes, copied in validate.
pub fn update_subresource(
    w: &mut World<'_>,
    dst: Option<Handle>,
    sub: u32,
    b: Option<Box3>,
    src: &[u8],
    src_pitch: u32,
    src_depth_pitch: u32,
) -> Result<(), Stop> {
    update(w, dst, sub, b, src, (src_pitch, src_depth_pitch), false)
}

/// A deferred context's UpdateSubresource replayed by ExecuteCommandList, which cannot retry: a
/// full heap is waited for under the lock, as com.rs record_staged waits (a B5 gap for W4).
pub fn replay_update_subresource(
    w: &mut World<'_>,
    dst: Option<Handle>,
    sub: u32,
    b: Option<Box3>,
    src: &[u8],
    src_pitch: u32,
    src_depth_pitch: u32,
) {
    let _ = update(w, dst, sub, b, src, (src_pitch, src_depth_pitch), true);
}

/// The recording f of an update needing need heap bytes: at once (the room was decided), or on a
/// replay inside com.rs's with_heap_room, its waits under the lock.
fn staged(w: &mut World<'_>, need: u64, replay: bool, f: impl FnOnce(&mut Recorder)) {
    if !replay {
        return f(w.rec);
    }
    let rec = &mut *w.rec;
    // SAFETY: the ticket's recorder (rec) outlives the wait.
    crate::recorder::with_heap_room(need, f, |g| Some(g(rec)), |t| unsafe { t.wait() });
}

fn update(
    w: &mut World<'_>,
    dst: Option<Handle>,
    sub: u32,
    b: Option<Box3>,
    src: &[u8],
    (src_pitch, src_depth_pitch): (u32, u32),
    replay: bool,
) -> Result<(), Stop> {
    let Some(dst) = dst else { return Ok(()) };
    let info = resource_info(&w.objs, Some(dst));
    let plan = update_plan(&info, sub, b.as_ref(), src_pitch, src_depth_pitch);
    update_planned(w, dst, &info, plan, sub, b, src, replay)
}

/// [update] with dst's description and plan already taken under this lock (UpdateSubresource's
/// single locked section, VMMATE_D3D_UPD_FAST).
#[allow(
    clippy::too_many_arguments,
    reason = "update's arguments plus what it looked up"
)]
pub fn update_planned(
    w: &mut World<'_>,
    dst: Handle,
    info: &ResInfo,
    plan: Option<UpdatePlan>,
    sub: u32,
    b: Option<Box3>,
    src: &[u8],
    replay: bool,
) -> Result<(), Stop> {
    let info = *info;
    let Some(plan) = plan.filter(|p| p.len() as usize <= src.len()) else {
        if info.cpu_read || info.mappable {
            drop_ahead(w, &[(info.id, sub)], false);
        }
        return Ok(());
    };
    let need = match plan {
        UpdatePlan::Texture {
            row_bytes,
            rows,
            slices,
            ..
        } => crate::recorder::heap_need([row_bytes.saturating_mul(rows).saturating_mul(slices)]),
        UpdatePlan::Buffer { l, r } => crate::recorder::heap_need([(r - l) as usize]),
    };
    if !replay {
        heap_room(w, need)?;
    }
    if info.cpu_read || info.mappable {
        drop_ahead(w, &[(info.id, sub)], false);
    }
    match plan {
        UpdatePlan::Buffer { l, r } => {
            let s = &src[..(r - l) as usize];
            staged(w, need, replay, |r| r.update_buffer(info.id, l, s));
            if let Some(Obj::Buffer(buf)) = w.objs.get_mut(dst, Kind::Buffer)
                && let Some(d) = buf.shadow.get_mut(l as usize..r as usize)
            {
                d.copy_from_slice(s);
            }
        }
        UpdatePlan::Texture {
            geo,
            row_bytes,
            rows,
            slices,
            pitch,
            slice_pitch,
            len,
        } => {
            let v = Volume {
                slice: Upload {
                    src: &src[..len as usize],
                    src_pitch: pitch,
                    row_bytes: geo.row_bytes,
                    rows,
                    block: geo.block,
                },
                slices,
                depth_pitch: slice_pitch,
            };
            let Some(shape) = info.shape else {
                return Ok(());
            };
            let g = shape.sub(sub);
            let wire = b.as_ref().map(wire_box);
            staged(w, need, replay, |r| {
                r.update_volume(info.id, sub, wire, g.extent, &v)
            });
            if sub != 0 {
                return Ok(());
            }
            let b = b.unwrap_or(Box3 {
                right: g.extent.right,
                bottom: g.extent.bottom,
                back: g.extent.back,
                ..Default::default()
            });
            let f = shape.format;
            let (left, top) = (x_offset(f, b.left), (b.top / g.block.max(1)) as usize);
            let front = if info.dim == DIM_TEX3D {
                b.front as usize
            } else {
                0
            };
            with_shadow(&mut w.objs, dst, |d, spitch, _, srows| {
                let s = &v.slice;
                for z in 0..v.slices {
                    for r in 0..s.rows {
                        let from = z * v.depth_pitch + r * s.src_pitch;
                        let to = ((front + z) * srows + top + r) * spitch + left;
                        if let (Some(out), Some(row)) = (
                            d.get_mut(to..to + row_bytes),
                            s.src.get(from..from + row_bytes),
                        ) {
                            out.copy_from_slice(row);
                        }
                    }
                }
            });
        }
    }
    Ok(())
}

/// [update_planned] of an inline constant buffer with no CPU access (UPD1-B, VMMATE_D3D_UPD_DIRECT):
/// fill copies the app's bytes once, straight into the recorder's copy of the buffer, and the CPU
/// shadow (if any) takes them from there. None, with nothing done, for any other update. A fault
/// in fill leaves the bytes it wrote in the recorder's copy (the buffer counts as updated there,
/// as a partial write) and the shadow takes the same bytes.
pub fn update_inline_planned(
    w: &mut World<'_>,
    dst: Handle,
    info: &ResInfo,
    plan: Option<UpdatePlan>,
    fill: impl FnOnce(&mut [u8]) -> Result<(), Stop>,
) -> Option<Result<(), Stop>> {
    let Some(UpdatePlan::Buffer { l, r }) = plan else {
        return None;
    };
    if info.cpu_read || info.mappable || !w.rec.is_inline(info.id) {
        return None;
    }
    let len = (r - l) as usize;
    let done = w.rec.update_inline_with(info.id, l, len, fill)?;
    // after a fault part way as well: the shadow keeps what the recorder holds (what the GPU sees)
    if let Some(Obj::Buffer(buf)) = w.objs.get_mut(dst, Kind::Buffer)
        && let Some(d) = buf.shadow.get_mut(l as usize..r as usize)
    {
        d.copy_from_slice(w.rec.inline_bytes(info.id, l, len));
    }
    Some(done)
}

// ---- readbacks

/// Reads subresource 0 (or the whole buffer) back into the CPU shadow (com.rs read_back_shadow).
/// Blocks inside the recorder (a W4 gap: B5 wants it as a fence wait).
fn read_back_shadow(w: &mut World<'_>, res: Handle, info: &ResInfo) {
    let rec = &mut *w.rec;
    match info.shape {
        Some(shape) => {
            let rg = region_of(info.id, 0, &shape.sub(0));
            with_shadow(&mut w.objs, res, |d, pitch, _, rows| {
                readback_into(rec, &rg, false, d, pitch, pitch * rows)
            });
        }
        None => {
            with_shadow(&mut w.objs, res, |d, _, _, _| {
                let n = d.len();
                let rg = Rg {
                    resource: info.id,
                    subresource: 0,
                    extent: Default::default(),
                    row_bytes: n,
                    rows: 1,
                    slices: 1,
                    block: 1,
                };
                readback_into(rec, &rg, true, d, n, n)
            });
        }
    }
}

/// Map(READ)'s readback of rg into d under the lock (com.rs readback_into without F3's unlocked
/// wait: the recorder waits inside, a W4 gap).
fn readback_into(
    r: &mut Recorder,
    rg: &Rg,
    buffer: bool,
    d: &mut [u8],
    pitch: usize,
    slice: usize,
) {
    if buffer {
        r.readback_buffer(rg.resource, d);
    } else {
        r.readback(rg, d, pitch, slice);
    }
}

// ---- Map and Unmap

/// Map with a non-null pMappedResource (com.rs map / map_inner).
pub fn map<G: Guest>(
    w: &mut World<'_>,
    g: &G,
    res: Option<Handle>,
    sub: u32,
    ty: u32,
    flags: u32,
) -> Result<Mapped32, Fail> {
    let res = res.ok_or(Fail::Hr(hr::E_POINTER))?;
    map_with(w, g, res, sub, ty, flags, false)
}

#[cfg(test)]
thread_local! {
    /// Tests: forces the next [map_null] call to return a fence Stop before pushing any map.
    static MAP_NULL_FENCE_STOP: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Map with a null pointer (MapOnDefaultTextures): only a default texture with CPU access.
pub fn map_null<G: Guest>(
    w: &mut World<'_>,
    g: &G,
    res: Option<Handle>,
    sub: u32,
    ty: u32,
    flags: u32,
) -> Result<(), Fail> {
    let res = res.ok_or(Fail::Hr(hr::E_POINTER))?;
    let info = resource_info(&w.objs, Some(res));
    if !default_texture(&info) {
        return Err(Fail::Hr(hr::E_INVALIDARG));
    }
    #[cfg(test)]
    if let Some(f) = MAP_NULL_FENCE_STOP.with(std::cell::Cell::take) {
        return Err(Fail::Stop(w.fence(f)));
    }
    let direct = ty == MAP_WRITE;
    let m = map_with(w, g, res, sub, ty, flags, direct)?;
    if let Some(e) = w
        .dev
        .xfer
        .maps
        .iter_mut()
        .find(|e| e.id == info.id && e.sub == sub)
    {
        e.cpu = Some((m.data, m.row_pitch, m.depth_pitch));
        e.direct = direct;
    }
    Ok(())
}

/// Whether subresource sub of resource id is mapped with a null pointer.
pub fn null_mapped(w: &World<'_>, id: u32, sub: u32) -> bool {
    w.dev
        .xfer
        .maps
        .iter()
        .any(|m| m.id == id && m.sub == sub && m.cpu.is_some())
}

/// A map of sub this one replaces wrote the shadow in place in com.rs: its block goes back into
/// the shadow first (a guest read; a fault returns before anything changed).
fn flush_remap<G: Guest>(
    w: &mut World<'_>,
    g: &G,
    res: Handle,
    id: u32,
    sub: u32,
) -> Result<(), Fail> {
    let Some((a, n)) = w
        .dev
        .xfer
        .maps
        .iter()
        .find(|m| m.id == id && m.sub == sub && m.temp.is_none())
        .and_then(|m| m.block)
    else {
        return Ok(());
    };
    let mut bytes = vec![0u8; n as usize];
    g.read(a, &mut bytes).map_err(|f| Fail::Stop(f.into()))?;
    with_shadow(&mut w.objs, res, |d, _, _, _| {
        let k = d.len().min(bytes.len());
        d[..k].copy_from_slice(&bytes[..k]);
    });
    Ok(())
}

/// com.rs map_with; null_write: a null-pointer WRITE map of a default texture.
#[allow(clippy::too_many_arguments, reason = "mirrors com.rs map_with")]
pub fn map_with<G: Guest>(
    w: &mut World<'_>,
    g: &G,
    res: Handle,
    sub: u32,
    ty: u32,
    flags: u32,
    null_write: bool,
) -> Result<Mapped32, Fail> {
    let i = resource_info(&w.objs, Some(res));
    let buffer = i.dim == DIM_BUFFER;
    if i.id != 0 && !crate::resdesc::map_ok(i.usage, i.cpu, buffer, ty) {
        return Err(Fail::Hr(hr::E_INVALIDARG));
    }
    if matches!(ty, MAP_WRITE_DISCARD | MAP_WRITE_NO_OVERWRITE)
        && sub == 0
        && matches!(w.objs.get(res, Kind::Buffer), Some(Obj::Buffer(b)) if b.ctx.dynamic.is_some())
    {
        return map_dynamic(w, res, ty == MAP_WRITE_DISCARD);
    }
    flush_remap(w, g, res, i.id, sub)?;
    let no_wait = flags & MAP_DO_NOT_WAIT != 0;
    let default_buf = i.usage == USAGE_DEFAULT && buffer && i.mappable;
    if default_buf {
        sync_default_buffer(w, res, &i, no_wait)?;
        return map_shadow(w, g, res, &i, sub, ty);
    }
    let default_tex = default_texture(&i);
    let mut readback = is_read(ty) && i.cpu_read || default_tex && !null_write;
    // B5: the take below would wait for its read-ahead; decided before anything changes
    if readback && !no_wait && !default_tex {
        let ra = &w.dev.xfer.ahead;
        let shadow_current = sub == 0 && !ra.off && !ra.gpu_dirty.is_dirty((i.id, 0));
        if !shadow_current
            && let Some(f) = ra
                .entries
                .get(&(i.id, sub))
                .filter(|a| a.fence != 0)
                .map(|a| a.fence)
            && !w.rec.poll_completed(f)
            && !w.rec.gpu_removed()
        {
            return Err(Fail::Stop(w.fence(f)));
        }
    }
    if crate::retire2::write_map_checks_copies(
        crate::retire2::on(),
        ty == MAP_WRITE,
        sub,
        i.cpu_read,
        i.mappable && !default_tex,
    ) && w.dev.xfer.ahead.gpu_dirty.take((i.id, 0))
    {
        read_back_shadow(w, res, &i);
    }
    if readback
        && default_tex
        && no_wait
        && let Some(shape) = i.shape
        && sub < shape.subresources()
    {
        let key = (i.id, sub);
        let now = w.rec.commands_recorded();
        let ra = &w.dev.xfer.ahead;
        let current = ra.tex_issued.get(&key) == Some(&now)
            && ra.entries.get(&key).is_some_and(|a| a.fence != 0);
        if !current {
            ahead_region(w, key, &region_of(i.id, sub, &shape.sub(sub)), false);
            let after = w.rec.commands_recorded();
            let ra = &mut w.dev.xfer.ahead;
            if ra.tex_issued.len() >= 4096 {
                ra.tex_issued.clear();
            }
            ra.tex_issued.insert(key, after);
        }
    }
    let mut early: Option<Vec<u8>> = None;
    {
        let ra = &mut w.dev.xfer.ahead;
        if readback && !default_tex && sub == 0 && !ra.off && !ra.gpu_dirty.is_dirty((i.id, 0)) {
            readback = false;
        }
        if readback && sub == 0 {
            ra.gpu_dirty.clean((i.id, 0));
        }
    }
    if readback && (!default_tex || no_wait) {
        readback = !match i.shape {
            Some(shape) if sub != 0 => {
                let g = shape.sub(sub);
                let slice = g.row_bytes * g.rows;
                let hit = take_ahead(w, i.id, sub, no_wait)?;
                if hit {
                    let mut temp = vec![0u8; slice * g.slices];
                    copy_ahead(&w.dev.xfer, (i.id, sub), &mut temp, g.row_bytes, slice);
                    early = Some(temp);
                }
                hit
            }
            _ => {
                let hit = take_ahead(w, i.id, sub, no_wait)?;
                if hit {
                    ahead_into_shadow(w, res, (i.id, sub));
                }
                hit
            }
        };
    }
    match i.shape {
        Some(shape) if sub != 0 => {
            if sub >= shape.subresources() {
                return Err(Fail::Hr(hr::E_INVALIDARG));
            }
            let geo = shape.sub(sub);
            let slice = geo.row_bytes * geo.rows;
            let mut temp = early.unwrap_or_else(|| vec![0u8; slice * geo.slices]);
            if readback {
                readback_into(
                    w.rec,
                    &region_of(i.id, sub, &geo),
                    false,
                    &mut temp,
                    geo.row_bytes,
                    slice,
                );
            }
            push_map(
                w,
                g,
                &i,
                sub,
                ty,
                None,
                Some(temp),
                (geo.row_bytes as u32, slice as u32),
            )
        }
        _ => {
            if readback {
                read_back_shadow(w, res, &i);
            }
            map_shadow(w, g, res, &i, sub, ty)
        }
    }
}

/// A DYNAMIC buffer mapped in place: its region of the guest dynamic pool.
fn map_dynamic(w: &mut World<'_>, res: Handle, discard: bool) -> Result<Mapped32, Fail> {
    let decided = match w.objs.get_mut(res, Kind::Buffer) {
        Some(Obj::Buffer(b)) => b
            .ctx
            .dynamic
            .as_mut()
            .map_or(Ok(()), |dm| dm.decide(w.rec, discard)),
        _ => Ok(()),
    };
    if let Err(f) = decided {
        return Err(Fail::Stop(w.fence(f)));
    }
    let x = &mut w.dev.xfer;
    let region = x.dynpool;
    let Some(Obj::Buffer(b)) = w.objs.get_mut(res, Kind::Buffer) else {
        return Err(Fail::Hr(hr::E_INVALIDARG));
    };
    let size = b.desc.size;
    let Some(dm) = b.ctx.dynamic.as_mut() else {
        return Err(Fail::Hr(hr::E_INVALIDARG));
    };
    let initial = if dm.started() {
        Vec::new()
    } else {
        b.shadow.clone()
    };
    let p = dm
        .map(w.rec, x.pool.as_mut(), discard, &initial, &mut |len| {
            xfer_mem::dyn_alloc(region, len)
        })
        .ok_or(Fail::Hr(hr::E_OUTOFMEMORY))?;
    let data = xfer_mem::guest_of(region, p).ok_or(Fail::Hr(hr::E_OUTOFMEMORY))?;
    Ok(Mapped32 {
        data,
        row_pitch: size,
        depth_pitch: size,
    })
}

/// Brings a mappable default buffer's CPU shadow up to date before a Map (com.rs
/// sync_default_buffer). Without no_wait the readback blocks inside the recorder (a W4 gap).
fn sync_default_buffer(
    w: &mut World<'_>,
    res: Handle,
    info: &ResInfo,
    no_wait: bool,
) -> Result<(), Fail> {
    const UAV_OR_SO: u32 = BIND_UAV | BIND_SO;
    let epoch = w.rec.uav_writes();
    let key = (info.id, 0);
    let ra = &w.dev.xfer.ahead;
    let need = info.bind & BIND_RTV != 0
        || ra.gpu_dirty.is_dirty(key)
        || (info.bind & UAV_OR_SO != 0 && ra.uav_seen.get(&info.id) != Some(&epoch));
    if !need {
        return Ok(());
    }
    let mut taken = false;
    if no_wait && !ra.off {
        let current = ra.issued.get(&info.id) == Some(&epoch)
            && ra.entries.get(&key).is_some_and(|a| a.fence != 0);
        let issued = current
            || ahead_region(w, key, &buffer_region(info.id, info.byte_width), true)
                && w.dev
                    .xfer
                    .ahead
                    .entries
                    .get(&key)
                    .is_some_and(|a| a.fence != 0);
        if issued {
            w.dev.xfer.ahead.issued.insert(info.id, epoch);
            taken = take_ahead(w, info.id, 0, true)?;
            if taken {
                ahead_into_shadow(w, res, key);
            }
        }
    }
    if !taken {
        read_back_shadow(w, res, info);
    }
    let ra = &mut w.dev.xfer.ahead;
    ra.gpu_dirty.clean(key);
    ra.issued.remove(&info.id);
    if ra.uav_seen.len() >= 4096 {
        ra.uav_seen.clear();
    }
    ra.uav_seen.insert(info.id, epoch);
    Ok(())
}

/// Maps subresource 0's CPU shadow (com.rs map_shadow): a readback-region block holding it.
fn map_shadow<G: Guest>(
    w: &mut World<'_>,
    g: &G,
    res: Handle,
    info: &ResInfo,
    sub: u32,
    ty: u32,
) -> Result<Mapped32, Fail> {
    let (pitch, rows) = with_shadow(&mut w.objs, res, |_, pitch, _, rows| (pitch, rows))
        .ok_or(Fail::Hr(hr::E_INVALIDARG))?;
    let pitches = (pitch as u32, pitch.saturating_mul(rows) as u32);
    push_map(w, g, info, sub, ty, Some(res), None, pitches)
}

/// Takes what the app wrote so far into res's mapped blocks into its shadow: com.rs hands the app
/// the shadow itself, so a copy from a resource that is still mapped, or a second Map of it, sees
/// those writes (Unmap still uploads).
pub fn pull_mapped<G: Guest>(w: &mut World<'_>, g: &G, res: Handle) -> Result<(), Stop> {
    if w.dev.xfer.maps.is_empty() {
        return Ok(());
    }
    let id = resource_info(&w.objs, Some(res)).id;
    let blocks: Vec<(u32, u32)> = w
        .dev
        .xfer
        .maps
        .iter()
        .filter(|m| m.id == id && m.ty != MAP_READ && !m.direct && m.temp.is_none())
        .filter_map(|m| m.block)
        .collect();
    for (a, n) in blocks {
        let mut b = vec![0u8; n as usize];
        g.read(a, &mut b)?;
        with_shadow(&mut w.objs, res, |d, _, _, _| {
            let k = d.len().min(b.len());
            d[..k].copy_from_slice(&b[..k]);
        });
    }
    Ok(())
}

/// Records a mapped subresource for Unmap, replacing an earlier map of it (com.rs push_map), and
/// copies what the app sees (temp, else res's shadow) into a block of the readback region.
#[allow(
    clippy::too_many_arguments,
    reason = "com.rs push_map and the block's source"
)]
fn push_map<G: Guest>(
    w: &mut World<'_>,
    g: &G,
    info: &ResInfo,
    sub: u32,
    ty: u32,
    res: Option<Handle>,
    temp: Option<Vec<u8>>,
    (row_pitch, depth_pitch): (u32, u32),
) -> Result<Mapped32, Fail> {
    let x = &mut w.dev.xfer;
    if let Some(i) = x.maps.iter().position(|m| m.id == info.id && m.sub == sub) {
        let old = x.maps.swap_remove(i);
        if let Some((a, n)) = old.block {
            xfer_mem::free(a, n);
        }
    }
    let readback = x.readback;
    let block = {
        let src: Option<&[u8]> = match (&temp, res) {
            (Some(t), _) => Some(t),
            (None, Some(h)) => match w.objs.get(h, w.objs.kind(h).unwrap_or(Kind::Buffer)) {
                Some(Obj::Buffer(b)) => Some(&b.shadow),
                Some(Obj::Texture(t)) => Some(&t.shadow),
                _ => None,
            },
            (None, None) => None,
        };
        match src {
            Some(s) if !s.is_empty() => {
                let n = u32::try_from(s.len()).map_err(|_| Fail::Hr(hr::E_OUTOFMEMORY))?;
                let a = xfer_mem::alloc(readback.base, n, BLOCK_ALIGN)
                    .ok_or(Fail::Hr(hr::E_OUTOFMEMORY))?;
                if g.write(a, s).is_err() {
                    xfer_mem::free(a, n);
                    return Err(Fail::Hr(hr::E_OUTOFMEMORY));
                }
                Some((a, n))
            }
            _ => None,
        }
    };
    w.dev.xfer.maps.push(Mapped {
        id: info.id,
        sub,
        ty,
        temp,
        cpu: None,
        direct: false,
        block,
    });
    Ok(Mapped32 {
        data: block.map_or(0, |b| b.0),
        row_pitch,
        depth_pitch,
    })
}

/// Unmap (com.rs unmap): the app's block is read back first (a fault returns before anything
/// changed), then the shadow or temporary is uploaded as com.rs does.
pub fn unmap<G: Guest>(
    w: &mut World<'_>,
    g: &G,
    res: Option<Handle>,
    sub: u32,
) -> Result<(), Stop> {
    let Some(res) = res else { return Ok(()) };
    if sub == 0
        && let Some(Obj::Buffer(b)) = w.objs.get_mut(res, Kind::Buffer)
        && let Some(dm) = b.ctx.dynamic.as_mut()
        && dm.started()
    {
        dm.unmap(w.rec, w.dev.xfer.pool.as_mut());
        return Ok(());
    }
    let info = resource_info(&w.objs, Some(res));
    let Some(idx) = w
        .dev
        .xfer
        .maps
        .iter()
        .position(|m| m.id == info.id && m.sub == sub)
    else {
        return Ok(());
    };
    let m = &w.dev.xfer.maps[idx];
    let bytes = match m.block {
        Some((a, n)) if m.ty != MAP_READ && !m.direct => {
            let mut b = vec![0u8; n as usize];
            g.read(a, &mut b)?;
            Some(b)
        }
        _ => None,
    };
    let mut m = w.dev.xfer.maps.swap_remove(idx);
    if let Some((a, n)) = m.block {
        xfer_mem::free(a, n);
    }
    if m.ty == MAP_READ {
        return Ok(());
    }
    drop_ahead(w, &[(info.id, sub)], true);
    if m.direct {
        return Ok(());
    }
    if let Some(b) = bytes {
        match &mut m.temp {
            Some(t) => {
                let k = t.len().min(b.len());
                t[..k].copy_from_slice(&b[..k]);
            }
            None => {
                with_shadow(&mut w.objs, res, |d, _, _, _| {
                    let k = d.len().min(b.len());
                    d[..k].copy_from_slice(&b[..k]);
                });
            }
        }
    }
    let Some(shape) = info.shape else {
        if let Some(Obj::Buffer(b)) = w.objs.get(res, Kind::Buffer) {
            w.rec.update_buffer(b.id, 0, &b.shadow);
        }
        return Ok(());
    };
    let geo = shape.sub(sub);
    let rec = &mut *w.rec;
    let upload = |rec: &mut Recorder, src: &[u8], pitch: usize, slice: usize| {
        let v = Volume {
            slice: Upload {
                src,
                src_pitch: pitch,
                row_bytes: geo.row_bytes,
                rows: geo.rows,
                block: geo.block,
            },
            slices: geo.slices,
            depth_pitch: slice,
        };
        rec.update_volume(info.id, sub, None, geo.extent, &v);
    };
    match &m.temp {
        Some(t) => upload(rec, t, geo.row_bytes, geo.row_bytes * geo.rows),
        None => {
            with_shadow(&mut w.objs, res, |d, pitch, _, rows| {
                upload(rec, d, pitch, pitch * rows)
            });
        }
    }
    Ok(())
}

// ---- ID3D11Device3::WriteToSubresource and ReadFromSubresource

/// Validated geometry for WriteToSubresource / ReadFromSubresource (checked before any app memory
/// is read or written).
#[derive(Clone, Copy, Debug)]
pub struct RwPlan {
    pub span: crate::d3d11caps::Span,
    pub total: usize,
}

fn rw_allowed(ty: u32, write: bool) -> bool {
    ty == MAP_READ_WRITE
        || if write {
            ty == MAP_WRITE
        } else {
            ty == MAP_READ
        }
}

fn rw_span(
    info: &ResInfo,
    sub: u32,
    b: Option<Box3>,
    map_row: usize,
    map_depth: usize,
    map_len: usize,
) -> Option<(crate::d3d11caps::Span, [u32; 6], SubGeo)> {
    let shape = info.shape?;
    if sub >= shape.subresources() {
        return None;
    }
    let g = shape.sub(sub);
    let e = g.extent;
    let bx = b.map_or([0, 0, 0, e.right, e.bottom, e.back], |b| {
        [b.left, b.top, b.front, b.right, b.bottom, b.back]
    });
    let blocks = e.right.div_ceil(g.block.max(1)) as usize;
    let s = crate::d3d11caps::box_span(
        bx,
        (e.right, e.bottom, e.back),
        g.block,
        g.row_bytes / blocks.max(1),
        (map_row, map_depth),
        map_len,
    )?;
    Some((s, bx, g))
}

fn guest_span_addr(base: u32, off: usize, len: usize, write: bool) -> Result<u32, Stop> {
    let addr = u64::from(base).checked_add(off as u64).and_then(|a| {
        a.checked_add(len as u64)
            .filter(|&end| end <= 1u64 << 32)
            .and_then(|_| u32::try_from(a).ok())
    });
    addr.ok_or(Stop::Fault(crate::guest::Fault {
        addr: u32::MAX,
        write,
    }))
}

/// Validates a WriteToSubresource or ReadFromSubresource call without changing state: checks
/// mappability, allowed map type and `d3d11caps::box_span` before any app memory is read.
pub fn rw_plan(
    w: &mut World<'_>,
    res: Handle,
    sub: u32,
    b: Option<Box3>,
    write: bool,
) -> Result<RwPlan, &'static str> {
    let info = resource_info(&w.objs, Some(res));
    let Some(shape) = info.shape else {
        return Err("unmappable resource");
    };
    if sub >= shape.subresources() {
        return Err("bad box");
    }
    let g = shape.sub(sub);
    let (map_row, map_depth, map_len) = if let Some(m) = w
        .dev
        .xfer
        .maps
        .iter()
        .find(|m| m.id == info.id && m.sub == sub && m.cpu.is_some())
    {
        if !rw_allowed(m.ty, write) {
            return Err("not allowed map type");
        }
        let Some((_, row, depth)) = m.cpu else {
            return Err("unmappable resource");
        };
        let (row, depth) = (row as usize, depth as usize);
        let len = m
            .block
            .map_or(0, |(_, n)| n as usize)
            .min(depth.saturating_mul(g.slices));
        (row, depth, len)
    } else {
        if !default_texture(&info) {
            return Err("unmappable resource");
        }
        let ty = if write { MAP_WRITE } else { MAP_READ };
        if !crate::resdesc::map_ok(info.usage, info.cpu, false, ty) {
            return Err("not allowed map type");
        }
        if sub == 0 {
            let Some((pitch, rows, len)) =
                with_shadow(&mut w.objs, res, |d, pitch, _, rows| (pitch, rows, d.len()))
            else {
                return Err("unmappable resource");
            };
            let depth = pitch.saturating_mul(rows);
            (pitch, depth, len.min(depth.saturating_mul(g.slices)))
        } else {
            let depth = g.row_bytes.saturating_mul(g.rows);
            (g.row_bytes, depth, depth.saturating_mul(g.slices))
        }
    };
    let Some((span, _, _)) = rw_span(&info, sub, b, map_row, map_depth, map_len) else {
        return Err("bad box");
    };
    let total = span
        .row_bytes
        .checked_mul(span.rows)
        .and_then(|n| n.checked_mul(span.slices))
        .ok_or("bad box")?;
    Ok(RwPlan { span, total })
}

/// Result of a locked WriteToSubresource / ReadFromSubresource phase: `Ok(Ok(v))` succeeded,
/// `Ok(Err(reason))` ignored the call (logged once per process per method), `Err(Stop)` tails.
pub type RwRes<T> = Result<Result<T, &'static str>, Stop>;

/// WriteToSubresource commit phase (com.rs `mapped_copy` with `write = true`): `packed` holds the
/// tightly packed box rows already copied out of guest memory outside the lock. Checks upload heap
/// room before any implicit map, and unmaps any implicit map on every exit path.
pub fn write_to_subresource<G: Guest>(
    w: &mut World<'_>,
    g: &G,
    res: Handle,
    sub: u32,
    b: Option<Box3>,
    packed: &[u8],
) -> RwRes<()> {
    let info = resource_info(&w.objs, Some(res));
    let Some(shape) = info.shape else {
        return Ok(Err("unmappable resource"));
    };
    if sub >= shape.subresources() {
        return Ok(Err("bad box"));
    }
    let existing = w
        .dev
        .xfer
        .maps
        .iter()
        .find(|m| m.id == info.id && m.sub == sub && m.cpu.is_some())
        .map(|m| (m.ty, m.direct));
    let implicit = existing.is_none();
    let will_direct = match existing {
        Some((ty, direct)) => {
            if !rw_allowed(ty, true) {
                return Ok(Err("not allowed map type"));
            }
            direct
        }
        None => {
            if !default_texture(&info) {
                return Ok(Err("unmappable resource"));
            }
            if !crate::resdesc::map_ok(info.usage, info.cpu, false, MAP_WRITE) {
                return Ok(Err("not allowed map type"));
            }
            true
        }
    };
    let plan = match rw_plan(w, res, sub, b, true) {
        Ok(p) => p,
        Err(reason) => return Ok(Err(reason)),
    };
    if packed.len() != plan.total {
        return Ok(Err("bad box"));
    }
    if will_direct {
        heap_room(w, crate::recorder::heap_need([packed.len()]))?;
    }
    if implicit {
        match map_null(w, g, Some(res), sub, MAP_WRITE, 0) {
            Ok(()) => {}
            Err(Fail::Stop(s)) => return Err(s),
            Err(Fail::Hr(_)) => return Ok(Err("cannot map resource")),
        }
    }
    let cleanup = |w: &mut World<'_>| {
        if implicit {
            let _ = unmap(w, g, Some(res), sub);
        }
    };
    let map_info = w
        .dev
        .xfer
        .maps
        .iter()
        .find(|m| m.id == info.id && m.sub == sub)
        .and_then(|m| {
            let (cpu, row, depth) = m.cpu?;
            Some((
                cpu,
                row as usize,
                depth as usize,
                m.block.map_or(0, |(_, n)| n as usize),
                m.ty,
                m.direct,
                m.temp.is_none(),
            ))
        });
    let Some((cpu, map_row, map_depth, block_len, ty, direct, is_shadow)) = map_info else {
        cleanup(w);
        return Ok(Err("unmappable resource"));
    };
    if !rw_allowed(ty, true) {
        cleanup(w);
        return Ok(Err("not allowed map type"));
    }
    let geo = shape.sub(sub);
    let map_len = block_len.min(map_depth.saturating_mul(geo.slices));
    let Some((s, bx, geo)) = rw_span(&info, sub, b, map_row, map_depth, map_len) else {
        cleanup(w);
        return Ok(Err("bad box"));
    };
    let Some(total) = s
        .row_bytes
        .checked_mul(s.rows)
        .and_then(|n| n.checked_mul(s.slices))
    else {
        cleanup(w);
        return Ok(Err("bad box"));
    };
    if packed.len() != total {
        cleanup(w);
        return Ok(Err("bad box"));
    }
    let mut off = 0usize;
    for z in 0..s.slices {
        for y in 0..s.rows {
            let mo = s.offset + z * map_depth + y * map_row;
            let addr = match guest_span_addr(cpu, mo, s.row_bytes, true) {
                Ok(a) => a,
                Err(st) => {
                    cleanup(w);
                    return Err(st);
                }
            };
            if let Err(f) = g.write(addr, &packed[off..off + s.row_bytes]) {
                cleanup(w);
                return Err(f.into());
            }
            off += s.row_bytes;
        }
    }
    if is_shadow {
        with_shadow(&mut w.objs, res, |d, _, _, _| {
            let mut so = 0usize;
            for z in 0..s.slices {
                for y in 0..s.rows {
                    let mo = s.offset + z * map_depth + y * map_row;
                    if let Some(dst) = d.get_mut(mo..mo + s.row_bytes) {
                        dst.copy_from_slice(&packed[so..so + s.row_bytes]);
                    }
                    so += s.row_bytes;
                }
            }
        });
    }
    if direct {
        let v = Volume {
            slice: Upload {
                src: packed,
                src_pitch: s.row_bytes,
                row_bytes: s.row_bytes,
                rows: s.rows,
                block: geo.block,
            },
            slices: s.slices,
            depth_pitch: s.row_bytes * s.rows,
        };
        let wire = gc::Box3 {
            left: bx[0],
            top: bx[1],
            front: bx[2],
            right: bx[3],
            bottom: bx[4],
            back: bx[5],
        };
        w.rec.order_after_clears();
        w.rec
            .update_volume(info.id, sub, Some(wire), geo.extent, &v);
    }
    if implicit {
        unmap(w, g, Some(res), sub)?;
    }
    Ok(Ok(()))
}

/// ReadFromSubresource locked phase (com.rs `mapped_copy` with `write = false`): validates before
/// any implicit map, copies the box rows out of the mapped guest block into a tightly packed Vec,
/// and unmaps any implicit map before returning so the caller can write to app memory unlocked.
pub fn read_from_subresource<G: Guest>(
    w: &mut World<'_>,
    g: &G,
    res: Handle,
    sub: u32,
    b: Option<Box3>,
) -> RwRes<(crate::d3d11caps::Span, Vec<u8>)> {
    let info = resource_info(&w.objs, Some(res));
    let Some(shape) = info.shape else {
        return Ok(Err("unmappable resource"));
    };
    if sub >= shape.subresources() {
        return Ok(Err("bad box"));
    }
    if let Err(reason) = rw_plan(w, res, sub, b, false) {
        return Ok(Err(reason));
    }
    let implicit = !null_mapped(w, info.id, sub);
    if implicit {
        match map_null(w, g, Some(res), sub, MAP_READ, 0) {
            Ok(()) => {}
            Err(Fail::Stop(s)) => return Err(s),
            Err(Fail::Hr(_)) => return Ok(Err("cannot map resource")),
        }
    }
    let cleanup = |w: &mut World<'_>| {
        if implicit {
            let _ = unmap(w, g, Some(res), sub);
        }
    };
    let map_info = w
        .dev
        .xfer
        .maps
        .iter()
        .find(|m| m.id == info.id && m.sub == sub)
        .and_then(|m| {
            let (cpu, row, depth) = m.cpu?;
            Some((
                cpu,
                row as usize,
                depth as usize,
                m.block.map_or(0, |(_, n)| n as usize),
                m.ty,
            ))
        });
    let Some((cpu, map_row, map_depth, block_len, ty)) = map_info else {
        cleanup(w);
        return Ok(Err("unmappable resource"));
    };
    if !rw_allowed(ty, false) {
        cleanup(w);
        return Ok(Err("not allowed map type"));
    }
    let geo = shape.sub(sub);
    let map_len = block_len.min(map_depth.saturating_mul(geo.slices));
    let Some((s, _, _)) = rw_span(&info, sub, b, map_row, map_depth, map_len) else {
        cleanup(w);
        return Ok(Err("bad box"));
    };
    let Some(total) = s
        .row_bytes
        .checked_mul(s.rows)
        .and_then(|n| n.checked_mul(s.slices))
    else {
        cleanup(w);
        return Ok(Err("bad box"));
    };
    let mut out = vec![0u8; total];
    let mut off = 0usize;
    for z in 0..s.slices {
        for y in 0..s.rows {
            let mo = s.offset + z * map_depth + y * map_row;
            let addr = match guest_span_addr(cpu, mo, s.row_bytes, false) {
                Ok(a) => a,
                Err(st) => {
                    cleanup(w);
                    return Err(st);
                }
            };
            if let Err(f) = g.read(addr, &mut out[off..off + s.row_bytes]) {
                cleanup(w);
                return Err(f.into());
            }
            off += s.row_bytes;
        }
    }
    if implicit {
        unmap(w, g, Some(res), sub)?;
    }
    Ok(Ok((s, out)))
}
