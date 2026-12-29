//! Reserved (tiled) textures on Metal placement sparse textures (`VMMATE_D3D12_TILED=1`,
//! default off: every method below is then today's `nyi`; docs/designs/d3d12-tiled.md).
//!
//! - CreateReservedResource(1, 2): tier 1, 2D textures; the tiling is
//!   `vmmate_d3d12::tiles`, the D3D11 texture is made sparse by the executor
//!   (`recorder::reserve_next`, `Ext::ReserveTexture`).
//! - UpdateTileMappings / CopyTileMappings: queue operations. The mapping table is updated and
//!   the runs sent in one queue job, so the table follows queue order (two app threads updating
//!   one resource cannot leave the table and the GPU disagreeing).
//! - CopyTiles: one CopyTextureRegion per standard tile, between a 64 KiB slot of the buffer
//!   (rows tile-width texels long) and the tile's box.
//!
//! Tier 1 makes reads and writes of unmapped tiles undefined, which the executor's fallbacks
//! rely on (full storage when Metal's tile shape does not fit, an always-resident packed tail).

use std::sync::OnceLock;

use vmmate_d3d12::tiles::{
    self, Coord, Desc, Entry, HeapRef, MapError, Range, RangeFlag, RegionSize, Run, Table,
    TileError, Tiling,
};
use vmmate_gpucmd::cmd::TileRun;

use super::list::{Cmd, Loc};
use super::*;

/// `VMMATE_D3D12_TILED=1`.
fn switch_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    #[cfg(test)]
    if tests::FORCE.load(Ordering::Relaxed) {
        return true;
    }
    *ON.get_or_init(|| crate::allon::on("VMMATE_D3D12_TILED"))
}

/// The device maps reserved textures: the switch is on and the GPU process said it can
/// (hello `PLACEMENT_SPARSE`).
fn available(core: &Core) -> bool {
    #[cfg(test)]
    if tests::FORCE.load(Ordering::Relaxed) {
        return true;
    }
    switch_on() && rec(&core.gpu, |r| r.maps_tiles()).unwrap_or(false)
}

/// OPTIONS.TiledResourcesTier.
pub(crate) fn tier(core: &Core) -> D3D12_TILED_RESOURCES_TIER {
    if available(core) {
        D3D12_TILED_RESOURCES_TIER_1
    } else {
        D3D12_TILED_RESOURCES_TIER_NOT_SUPPORTED
    }
}

/// FORMAT_SUPPORT2_TILED: the format has a standard tile shape (and the tier is not 0).
pub(crate) fn format_tiles(core: &Core, f: DXGI_FORMAT) -> bool {
    tiles::standard_shape(block_of(f)).is_some() && !is_depth(f) && available(core)
}

fn is_depth(f: DXGI_FORMAT) -> bool {
    matches!(
        f,
        DXGI_FORMAT_D32_FLOAT
            | DXGI_FORMAT_D24_UNORM_S8_UINT
            | DXGI_FORMAT_D16_UNORM
            | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
    )
}

/// A reserved texture's tiling and mapping table (in `ResInner::reserved`).
pub(crate) struct Reserved {
    pub(crate) tiling: Tiling,
    table: Mutex<Table>,
}

impl Reserved {
    /// The D3D12 tile shape (texels).
    pub(crate) fn tile(&self) -> (u32, u32) {
        (self.tiling.shape.w, self.tiling.shape.h)
    }
    /// The first packed mip (the mip count when none is packed).
    pub(crate) fn packed_mip(&self) -> u32 {
        self.tiling.packed.standard_mips
    }
}

/// The tiling of a reserved resource's description, or why it is refused.
fn tiling_of(d: &D3D12_RESOURCE_DESC) -> std::result::Result<Tiling, &'static str> {
    if d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        return Err("reserved buffers are not supported (tier 1 textures only)");
    }
    if d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D {
        return Err("reserved 1D and 3D textures are not supported (tier 1)");
    }
    if d.Layout != D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE {
        return Err("a reserved texture needs D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE");
    }
    if d.SampleDesc.Count > 1 {
        return Err("multisampled reserved textures are not supported");
    }
    if d.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL.0 != 0 || is_depth(d.Format) {
        return Err("depth-stencil reserved textures are not supported");
    }
    Tiling::new(&Desc {
        width: d.Width,
        height: d.Height,
        array: u32::from(d.DepthOrArraySize),
        mips: u32::from(d.MipLevels),
        block: block_of(d.Format),
    })
    .map_err(|e| match e {
        TileError::Format => "the format has no standard tile shape",
        TileError::Dimension => "the reserved texture's size is invalid",
        TileError::ArrayPacked => "tier 1: a reserved texture array's mips must all be whole tiles",
        TileError::TooManyTiles => "the reserved texture has more than 2^20 tiles",
    })
}

impl D12Device_Impl {
    pub(crate) fn create_reserved_resource(
        &self,
        desc: *const D3D12_RESOURCE_DESC,
        _state: D3D12_RESOURCE_STATES,
        _clear: *const D3D12_CLEAR_VALUE,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        if !available(&self.core) {
            nyi("ID3D12Device::CreateReservedResource");
            return Err(E_NOTIMPL.into());
        }
        // SAFETY: the app passes a valid description (or null).
        let mut d = *unsafe { desc.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        let tiling = tiling_of(&d).map_err(|why| {
            once12(&format!("CreateReservedResource: {why}"));
            // reserved buffers are the recorded tier-1 gap (design §4.1), not a bad argument
            Error::from(if d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
                E_NOTIMPL
            } else {
                E_INVALIDARG
            })
        })?;
        d.MipLevels = tiling.mips as u16;
        let inner = ResInner::reserved(
            &self.core,
            d,
            Reserved {
                table: Mutex::new(Table::new(&tiling)),
                tiling,
            },
        )?;
        if pp.is_null() {
            return Err(S_FALSE.into());
        }
        out(D12Resource::create(self.me(), inner), riid, pp)
    }
    pub(crate) fn create_reserved_resource1(
        &self,
        desc: *const D3D12_RESOURCE_DESC,
        state: D3D12_RESOURCE_STATES,
        clear: *const D3D12_CLEAR_VALUE,
        _session: Ref<ID3D12ProtectedResourceSession>,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        self.create_reserved_resource(desc, state, clear, riid, pp)
    }
    #[allow(clippy::too_many_arguments, reason = "the COM method's parameters")]
    pub(crate) fn create_reserved_resource2(
        &self,
        desc: *const D3D12_RESOURCE_DESC,
        _layout: D3D12_BARRIER_LAYOUT,
        clear: *const D3D12_CLEAR_VALUE,
        _session: Ref<ID3D12ProtectedResourceSession>,
        _ncast: u32,
        _cast: *const DXGI_FORMAT,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        self.create_reserved_resource(desc, D3D12_RESOURCE_STATE_COMMON, clear, riid, pp)
    }
    #[allow(clippy::too_many_arguments, reason = "the COM method's parameters")]
    pub(crate) fn get_resource_tiling(
        &self,
        res: Ref<ID3D12Resource>,
        total: *mut u32,
        packed: *mut D3D12_PACKED_MIP_INFO,
        shape: *mut D3D12_TILE_SHAPE,
        count: *mut u32,
        first: u32,
        subs: *mut D3D12_SUBRESOURCE_TILING,
    ) {
        if !switch_on() {
            nyi("ID3D12Device::GetResourceTiling");
            return;
        }
        let inner = res
            .as_ref()
            .and_then(|r| r.cast_object_ref::<D12Resource>().ok())
            .map(|r| r.inner.clone());
        let t = inner
            .as_ref()
            .and_then(|i| i.reserved.as_ref())
            .map(|r| &r.tiling);
        // SAFETY: out pointers from the app, each null-checked; `subs` has room for `*count`
        // entries (the API's contract).
        unsafe {
            if let Some(p) = total.as_mut() {
                *p = t.map_or(0, |t| t.total);
            }
            if let Some(p) = packed.as_mut() {
                *p = t.map_or(D3D12_PACKED_MIP_INFO::default(), |t| {
                    D3D12_PACKED_MIP_INFO {
                        NumStandardMips: t.packed.standard_mips as u8,
                        NumPackedMips: t.packed.packed_mips as u8,
                        NumTilesForPackedMips: t.packed.tiles,
                        StartTileIndexInOverallResource: t.packed.start,
                    }
                });
            }
            if let Some(p) = shape.as_mut() {
                *p = t.map_or(D3D12_TILE_SHAPE::default(), |t| D3D12_TILE_SHAPE {
                    WidthInTexels: t.shape.w,
                    HeightInTexels: t.shape.h,
                    DepthInTexels: t.shape.d,
                });
            }
            let Some(n) = count.as_mut() else { return };
            let have = t.map_or(0, |t| t.subresources().saturating_sub(first));
            let n_out = (*n).min(have);
            *n = n_out;
            let Some(t) = t else { return };
            if subs.is_null() {
                return;
            }
            for i in 0..n_out {
                let s = t.sub(first + i);
                *subs.add(i as usize) = match s {
                    Some(s) => D3D12_SUBRESOURCE_TILING {
                        WidthInTiles: s.w,
                        HeightInTiles: s.h as u16,
                        DepthInTiles: s.d as u16,
                        StartTileIndexInOverallResource: s.start,
                    },
                    None => D3D12_SUBRESOURCE_TILING {
                        StartTileIndexInOverallResource: D3D12_PACKED_TILE,
                        ..Default::default()
                    },
                };
            }
        }
    }
}

/// The reserved resource behind `r`, or None (logged once) for anything else.
fn reserved(r: &Ref<ID3D12Resource>, what: &str) -> Option<Arc<ResInner>> {
    let inner = r
        .as_ref()
        .and_then(|r| r.cast_object_ref::<D12Resource>().ok())
        .map(|r| r.inner.clone())?;
    if inner.reserved.is_none() {
        once12(&format!(
            "{what} on a resource that is not reserved: ignored"
        ));
        return None;
    }
    Some(inner)
}

/// `n` items at `p` (the API's arrays), or None when null.
///
/// # Safety
/// `p` is null or points to `n` items (the API's contract).
unsafe fn items<'a, T>(p: *const T, n: u32) -> Option<&'a [T]> {
    // SAFETY: caller contract.
    (!p.is_null()).then(|| unsafe { std::slice::from_raw_parts(p, n as usize) })
}

fn coord(c: &D3D12_TILED_RESOURCE_COORDINATE) -> Coord {
    Coord {
        x: c.X,
        y: c.Y,
        z: c.Z,
        sub: c.Subresource,
    }
}

fn region(s: &D3D12_TILE_REGION_SIZE) -> RegionSize {
    RegionSize {
        tiles: s.NumTiles,
        use_box: s.UseBox.as_bool(),
        w: s.Width,
        h: s.Height,
        d: s.Depth,
    }
}

/// The tile pool of heap `h` (created at its first mapping), with its size in tiles; None for
/// a CPU-visible heap (tiles map from default heaps only).
fn pool_of(core: &Core, h: &PlacedHeap) -> Option<HeapRef> {
    if h.cpu.is_some() {
        return None;
    }
    let mut slot = h.tile_pool.lock().ok()?;
    let pool = match &*slot {
        Some((_, id)) => *id,
        None => {
            let id = rec(&core.gpu, |r| {
                r.tile_pool(h.desc.SizeInBytes, h.texture_heap_id())
            })
            .unwrap_or(0);
            // (tests without a GPU executor: a pool id of their own)
            #[cfg(test)]
            let id = if id == 0 && tests::FORCE.load(Ordering::Relaxed) {
                tests::POOLS.fetch_add(1, Ordering::Relaxed)
            } else {
                id
            };
            // a refusal (no executor yet, a heap without whole tiles) is asked again next time
            if id != 0 {
                *slot = Some((core.gpu.clone(), id));
            }
            id
        }
    };
    let tiles = u32::try_from(h.desc.SizeInBytes / tiles::TILE_BYTES).unwrap_or(u32::MAX);
    (pool != 0).then_some(HeapRef { pool, tiles })
}

/// Sends `runs` of `res`'s texture to the executor, one record set per pool.
fn send(core: &Core, res: &ResInner, runs: &[Run]) {
    if runs.is_empty() {
        return;
    }
    let Some(id) = res
        .d11
        .lock()
        .ok()
        .and_then(|d| d.as_ref().map(crate::com::texture_id))
    else {
        return;
    };
    let mut pools: Vec<u32> = runs.iter().map(|r| r.pool).collect();
    pools.sort_unstable();
    pools.dedup();
    let _ = rec(&core.gpu, |r| {
        for pool in pools {
            let wire: Vec<TileRun> = runs
                .iter()
                .filter(|run| run.pool == pool)
                .map(|run| TileRun {
                    level: run.level,
                    slice: run.slice,
                    x: run.x,
                    y: run.y,
                    w: run.w,
                    heap_tile: run.heap_tile,
                })
                .collect();
            r.tile_mappings(id, pool, &wire);
        }
    });
}

fn map_error(what: &str, e: MapError) {
    once12(&format!("{what}: call dropped ({e:?})"));
}

impl D12Queue_Impl {
    #[allow(clippy::too_many_arguments, reason = "the COM method's parameters")]
    pub(crate) fn update_tile_mappings(
        &self,
        res: Ref<ID3D12Resource>,
        nregions: u32,
        coords: *const D3D12_TILED_RESOURCE_COORDINATE,
        sizes: *const D3D12_TILE_REGION_SIZE,
        heap: Ref<ID3D12Heap>,
        nranges: u32,
        flags: *const D3D12_TILE_RANGE_FLAGS,
        offsets: *const u32,
        counts: *const u32,
        _mapping_flags: D3D12_TILE_MAPPING_FLAGS,
    ) {
        const WHAT: &str = "UpdateTileMappings";
        if !switch_on() {
            nyi("ID3D12CommandQueue::UpdateTileMappings");
            return;
        }
        let Some(res) = reserved(&res, WHAT) else {
            return;
        };
        if nregions == 0 || nranges == 0 {
            return;
        }
        let total = res.reserved.as_ref().map_or(0, |r| r.tiling.total);
        // (the walk is capped at twice the resource's tiles: so are the arrays copied here)
        let cap = tiles::MAX_WALK.min(2 * u64::from(total));
        if u64::from(nregions) > cap || u64::from(nranges) > cap {
            return map_error(WHAT, MapError::TooLarge);
        }
        // SAFETY: the app's arrays hold `nregions` / `nranges` items where not null.
        let (coords, sizes, flags, offsets, counts) = unsafe {
            (
                items(coords, nregions),
                items(sizes, nregions),
                items(flags, nranges),
                items(offsets, nranges),
                items(counts, nranges),
            )
        };
        // vkd3d-proton's defaults: no coordinates, the resource's start; no sizes, one tile
        // a region (or the whole resource when there are no coordinates either)
        let regions: Vec<(Coord, RegionSize)> = (0..nregions as usize)
            .map(|i| {
                let c = coords.map_or(Coord::default(), |c| coord(&c[i]));
                let s = sizes.map_or(
                    RegionSize {
                        tiles: if coords.is_some() { 1 } else { total },
                        ..Default::default()
                    },
                    |s| region(&s[i]),
                );
                (c, s)
            })
            .collect();
        let mut ranges = Vec::with_capacity(nranges as usize);
        for i in 0..nranges as usize {
            let Some(flag) = RangeFlag::from_bits(flags.map_or(0, |f| f[i].0 as u32)) else {
                return map_error(WHAT, MapError::Flag);
            };
            ranges.push(Range {
                flag,
                offset: offsets.map_or(0, |o| o[i]),
                count: counts.map_or(u32::MAX, |c| c[i]),
            });
        }
        let heap = heap
            .as_ref()
            .and_then(|h| h.cast_object_ref::<D12Heap>().ok())
            .map(|h| h.inner.clone());
        // only ranges that map tiles need the heap's pool (NULL and SKIP ranges do not)
        let maps = ranges
            .iter()
            .any(|r| matches!(r.flag, RangeFlag::None | RangeFlag::ReuseSingle));
        let pool = match heap.as_ref().filter(|_| maps) {
            Some(h) => match pool_of(&self.core, h) {
                Some(p) => Some(p),
                None => return map_error(WHAT, MapError::NoHeap),
            },
            None => None,
        };
        let core = self.core.clone();
        self.core.queue_op(
            self.qid,
            Box::new(move || {
                let _q = core.replay.lock_counted(crate::bstats::Lock::Replay);
                let Some(r) = &res.reserved else { return };
                let runs = match r.table.lock() {
                    Ok(mut t) => t.update(&r.tiling, &regions, &ranges, pool),
                    Err(_) => return,
                };
                match runs {
                    Ok(runs) => send(&core, &res, &runs),
                    Err(e) => map_error(WHAT, e),
                }
                // the heap's pool outlives the records that name it
                drop(heap);
            }),
            None,
            false,
        );
    }
    pub(crate) fn copy_tile_mappings(
        &self,
        dst: Ref<ID3D12Resource>,
        dst_at: *const D3D12_TILED_RESOURCE_COORDINATE,
        src: Ref<ID3D12Resource>,
        src_at: *const D3D12_TILED_RESOURCE_COORDINATE,
        size: *const D3D12_TILE_REGION_SIZE,
        _flags: D3D12_TILE_MAPPING_FLAGS,
    ) {
        const WHAT: &str = "CopyTileMappings";
        if !switch_on() {
            nyi("ID3D12CommandQueue::CopyTileMappings");
            return;
        }
        let (Some(dst), Some(src)) = (reserved(&dst, WHAT), reserved(&src, WHAT)) else {
            return;
        };
        // SAFETY: the app passes valid coordinates and size.
        let (Some(dc), Some(sc), Some(size)) = (
            unsafe { dst_at.as_ref() },
            unsafe { src_at.as_ref() },
            unsafe { size.as_ref() },
        ) else {
            return;
        };
        let (dc, sc, size) = (coord(dc), coord(sc), region(size));
        let core = self.core.clone();
        self.core.queue_op(
            self.qid,
            Box::new(move || {
                let _q = core.replay.lock_counted(crate::bstats::Lock::Replay);
                let (Some(d), Some(s)) = (&dst.reserved, &src.reserved) else {
                    return;
                };
                // the source first: the same resource may be both
                let from: std::result::Result<Vec<Entry>, MapError> = match s.table.lock() {
                    Ok(t) => t.read_region(&s.tiling, sc, size),
                    Err(_) => return,
                };
                let runs = from.and_then(|from| match d.table.lock() {
                    Ok(mut t) => t.write_region(&d.tiling, dc, size, &from),
                    Err(_) => Ok(Vec::new()),
                });
                match runs {
                    Ok(runs) => send(&core, &dst, &runs),
                    Err(e) => map_error(WHAT, e),
                }
            }),
            None,
            false,
        );
    }
}

impl D12List_Impl {
    pub(crate) fn copy_tiles(
        &self,
        res: Ref<ID3D12Resource>,
        at: *const D3D12_TILED_RESOURCE_COORDINATE,
        size: *const D3D12_TILE_REGION_SIZE,
        buffer: Ref<ID3D12Resource>,
        start: u64,
        flags: D3D12_TILE_COPY_FLAGS,
    ) {
        const WHAT: &str = "CopyTiles";
        if !switch_on() {
            nyi("ID3D12GraphicsCommandList::CopyTiles");
            return;
        }
        let Some(tex) = reserved(&res, WHAT) else {
            return;
        };
        let Some(buf) = buffer
            .as_ref()
            .and_then(|b| b.cast_object_ref::<D12Resource>().ok())
            .map(|b| b.inner.clone())
            .filter(|b| b.is_buffer())
        else {
            return;
        };
        // SAFETY: the app passes a valid coordinate and size.
        let (Some(at), Some(size)) = (unsafe { at.as_ref() }, unsafe { size.as_ref() }) else {
            return;
        };
        let Some(t) = tex.reserved.as_ref().map(|r| &r.tiling) else {
            return;
        };
        let (copies, packed) = match tiles::copy_tiles(t, coord(at), region(size)) {
            Ok(c) => c,
            Err(e) => return map_error(WHAT, e),
        };
        if packed > 0 {
            once12("CopyTiles of packed-mip tiles: skipped (their layout is opaque)");
        }
        // every tile's 64 KiB slot inside the buffer
        let end = copies
            .last()
            .and_then(|c| (u64::from(c.index) + 1).checked_mul(tiles::TILE_BYTES))
            .and_then(|n| n.checked_add(start));
        if end.is_some_and(|e| e > buf.desc.Width) || (!copies.is_empty() && end.is_none()) {
            return map_error(WHAT, MapError::Coordinates);
        }
        // NONE behaves as to-buffer (vkd3d-proton)
        let to_tex = flags.0 & D3D12_TILE_COPY_FLAG_LINEAR_BUFFER_TO_SWIZZLED_TILED_RESOURCE.0 != 0;
        let row_pitch = t.shape.w / t.block.w * t.block.bytes;
        for c in copies {
            let Some(offset) = u64::from(c.index)
                .checked_mul(tiles::TILE_BYTES)
                .and_then(|o| o.checked_add(start))
            else {
                return;
            };
            let fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: offset,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                    Format: tex.desc.Format,
                    Width: c.w,
                    Height: c.h,
                    Depth: 1,
                    RowPitch: row_pitch,
                },
            };
            let placed = Loc::Placed(buf.clone(), fp);
            let sub = Loc::Sub(tex.clone(), c.sub);
            self.push(if to_tex {
                Cmd::CopyTexture {
                    dst: sub,
                    at: [c.x, c.y, 0],
                    src: placed,
                    sbox: None,
                }
            } else {
                Cmd::CopyTexture {
                    dst: placed,
                    at: [0, 0, 0],
                    src: sub,
                    sbox: Some(D3D12_BOX {
                        left: c.x,
                        top: c.y,
                        front: 0,
                        right: c.x + c.w,
                        bottom: c.y + c.h,
                        back: 1,
                    }),
                }
            });
        }
    }
}

#[cfg(test)]
mod tests;
