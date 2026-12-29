//! Reserved (tiled) textures, the platform-independent part (docs/designs/d3d12-tiled.md):
//! D3D12's standard tile shapes, tier-1 mip packing and subresource tilings
//! (`GetResourceTiling`), tile indices from coordinates and regions, the region x range walk of
//! `ID3D12CommandQueue::UpdateTileMappings` (vkd3d-proton's semantics: the last mapping of a
//! tile wins, invalid tiles are skipped, a heap tile past the heap fails the whole call),
//! `CopyTileMappings`, `CopyTiles`' per-tile boxes, and the per-resource mapping table the
//! front keeps (tile -> heap pool, heap tile) with the runs the executor maps.
//!
//! Tier 1 only: 2D textures (arrays allowed), 64 KiB tiles; the first mip whose width or
//! height is not a multiple of the tile, and every coarser one, are packed; arrays may not have
//! packed mips. Every count and coordinate comes from the app and is checked here.

use crate::footprint::{Block, MAX_DEPTH_OR_ARRAY, MAX_DIM, MAX_MIPS};

/// D3D12_TILED_RESOURCE_TILE_SIZE_IN_BYTES.
pub const TILE_BYTES: u64 = 65536;
/// The most tiles one reserved texture may have (64 GiB of address space); larger ones are
/// refused at creation (the front's table is 8 bytes a tile).
pub const MAX_TILES: u32 = 1 << 20;
/// The most region tiles one UpdateTileMappings / CopyTileMappings / CopyTiles call may walk;
/// a call past it is refused whole (an app's legitimate call touches at most its resource's
/// tiles, which [`MAX_TILES`] bounds).
pub const MAX_WALK: u64 = 1 << 22;
/// [`Run::heap_tile`] of a run that unmaps.
pub const UNMAPPED_TILE: u32 = u32::MAX;

/// A tile's extent in texels (D3D12_TILE_SHAPE).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shape {
    pub w: u32,
    pub h: u32,
    pub d: u32,
}

/// D3D12's standard 2D tile shape for a format's block: 65536 / bytes elements (texels or
/// blocks), as wide as high or twice as wide, in texels. None for formats without one
/// (packed pairs like R8G8_B8G8, 96-bit texels, planar and unknown formats).
pub fn standard_shape(b: Block) -> Option<Shape> {
    let (bw, bh) = match (b.w, b.h) {
        (1, 1) => (1, 1),
        (4, 4) if matches!(b.bytes, 8 | 16) => (4, 4),
        _ => return None,
    };
    if !matches!(b.bytes, 1 | 2 | 4 | 8 | 16) {
        return None;
    }
    let elements = (TILE_BYTES / u64::from(b.bytes)) as u32;
    // elements is a power of two: 2^k -> (2^ceil(k/2), 2^floor(k/2))
    let k = elements.trailing_zeros();
    let (ew, eh) = (1u32 << k.div_ceil(2), 1u32 << (k / 2));
    Some(Shape {
        w: ew * bw,
        h: eh * bh,
        d: 1,
    })
}

/// What CreateReservedResource's description contributes (2D textures only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Desc {
    pub width: u64,
    pub height: u32,
    pub array: u32,
    /// 0 means the full chain (D3D12).
    pub mips: u32,
    pub block: Block,
}

/// Why a reserved texture cannot be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TileError {
    /// The format has no standard tile shape.
    Format,
    /// Zero or past D3D12's limits, or a block-compressed size that is not whole blocks.
    Dimension,
    /// Tier 1: an array whose mips do not all fill whole tiles.
    ArrayPacked,
    /// More than [`MAX_TILES`] tiles.
    TooManyTiles,
}

/// One standard subresource's tile grid (D3D12_SUBRESOURCE_TILING).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubTiling {
    pub w: u32,
    pub h: u32,
    pub d: u32,
    /// Its first tile's index in the whole resource.
    pub start: u32,
}

/// D3D12_PACKED_MIP_INFO.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Packed {
    pub standard_mips: u32,
    pub packed_mips: u32,
    pub tiles: u32,
    /// 0 when nothing is packed (D3D12's convention).
    pub start: u32,
}

/// A reserved texture's tiling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tiling {
    pub shape: Shape,
    pub block: Block,
    pub width: u32,
    pub height: u32,
    pub mips: u32,
    pub array: u32,
    /// Per subresource (mip + slice x mips): None for packed mips.
    subs: Vec<Option<SubTiling>>,
    /// The standard subresources in tile order (their starts ascend).
    std: Vec<u32>,
    pub packed: Packed,
    pub total: u32,
}

/// D3D12_TILED_RESOURCE_COORDINATE.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Coord {
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub sub: u32,
}

/// D3D12_TILE_REGION_SIZE.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RegionSize {
    pub tiles: u32,
    pub use_box: bool,
    pub w: u32,
    pub h: u16,
    pub d: u16,
}

/// Where a tile is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Loc {
    /// Tile (x, y) of mip `level` of array slice `slice`.
    Standard {
        level: u32,
        slice: u32,
        x: u32,
        y: u32,
    },
    /// Tile `i` of the packed mips.
    Packed { i: u32 },
}

/// The extent of mip `level` (texels; at least 1).
fn mip_dim(v: u32, level: u32) -> u32 {
    (v >> level.min(31)).max(1)
}

impl Tiling {
    pub fn new(d: &Desc) -> Result<Tiling, TileError> {
        let shape = standard_shape(d.block).ok_or(TileError::Format)?;
        if d.width == 0
            || d.height == 0
            || d.width > MAX_DIM
            || u64::from(d.height) > MAX_DIM
            || d.array == 0
            || d.array > MAX_DEPTH_OR_ARRAY
            || d.mips > MAX_MIPS
        {
            return Err(TileError::Dimension);
        }
        let width = d.width as u32;
        if !width.is_multiple_of(d.block.w) || !d.height.is_multiple_of(d.block.h) {
            return Err(TileError::Dimension);
        }
        let full = 32 - width.max(d.height).leading_zeros();
        let mips = if d.mips == 0 { full } else { d.mips };
        if mips > full {
            return Err(TileError::Dimension);
        }
        let standard = (0..mips)
            .take_while(|&l| {
                mip_dim(width, l).is_multiple_of(shape.w)
                    && mip_dim(d.height, l).is_multiple_of(shape.h)
            })
            .count() as u32;
        if standard < mips && d.array > 1 {
            return Err(TileError::ArrayPacked);
        }
        let mut subs = Vec::with_capacity((mips * d.array) as usize);
        let mut std = Vec::new();
        let mut total: u64 = 0;
        for _slice in 0..d.array {
            for l in 0..mips {
                if l >= standard {
                    subs.push(None);
                    continue;
                }
                std.push(subs.len() as u32);
                let (w, h) = (mip_dim(width, l) / shape.w, mip_dim(d.height, l) / shape.h);
                subs.push(Some(SubTiling {
                    w,
                    h,
                    d: 1,
                    start: total as u32,
                }));
                total += u64::from(w) * u64::from(h);
                if total > u64::from(MAX_TILES) {
                    return Err(TileError::TooManyTiles);
                }
            }
        }
        let packed = if standard < mips {
            // the packed levels' bytes in whole blocks, in whole tiles (at least one); the
            // executor backs them itself, so this is only D3D12's accounting
            let bytes: u64 = (standard..mips)
                .map(|l| {
                    let bw = u64::from(mip_dim(width, l).div_ceil(d.block.w));
                    let bh = u64::from(mip_dim(d.height, l).div_ceil(d.block.h));
                    bw * bh * u64::from(d.block.bytes)
                })
                .sum();
            let tiles = bytes.div_ceil(TILE_BYTES).max(1) as u32;
            let p = Packed {
                standard_mips: standard,
                packed_mips: mips - standard,
                tiles,
                start: total as u32,
            };
            total += u64::from(tiles);
            p
        } else {
            Packed {
                standard_mips: mips,
                ..Packed::default()
            }
        };
        if total > u64::from(MAX_TILES) {
            return Err(TileError::TooManyTiles);
        }
        Ok(Tiling {
            shape,
            block: d.block,
            width,
            height: d.height,
            mips,
            array: d.array,
            subs,
            std,
            packed,
            total: total as u32,
        })
    }

    pub fn subresources(&self) -> u32 {
        self.mips * self.array
    }

    /// Subresource `sub`'s tile grid; None for a packed mip or past the last subresource.
    pub fn sub(&self, sub: u32) -> Option<SubTiling> {
        self.subs.get(sub as usize).copied().flatten()
    }

    /// The tile a coordinate names, or None outside the resource (a packed subresource's
    /// tiles are numbered by `x` across the packed tail).
    pub fn index(&self, c: Coord) -> Option<u32> {
        if c.sub >= self.subresources() {
            return None;
        }
        match self.sub(c.sub) {
            Some(s) => (c.x < s.w && c.y < s.h && c.z < s.d)
                .then(|| s.start + c.x + s.w * (c.y + s.h * c.z)),
            None => {
                (c.y == 0 && c.z == 0 && c.x < self.packed.tiles).then(|| self.packed.start + c.x)
            }
        }
    }

    /// Tile `i` of a region starting at `c`: with a box, x then y then z inside it; without,
    /// the `i`-th tile after `c` in resource order (it may run into the next subresources).
    pub fn region_tile(&self, c: Coord, size: RegionSize, i: u32) -> Option<u32> {
        if !size.use_box {
            let t = u64::from(self.index(c)?) + u64::from(i);
            return (t < u64::from(self.total)).then_some(t as u32);
        }
        let (w, h) = (size.w.max(1), u32::from(size.h).max(1));
        let at = Coord {
            x: c.x.checked_add(i % w)?,
            y: c.y.checked_add((i / w) % h)?,
            z: c.z.checked_add(i / w / h)?,
            sub: c.sub,
        };
        self.index(at)
    }

    /// The number of tiles a region covers (a box's volume, else its count), checked against
    /// [`MAX_WALK`].
    pub fn region_len(size: RegionSize) -> Option<u32> {
        let n = if size.use_box {
            u64::from(size.w) * u64::from(size.h) * u64::from(size.d)
        } else {
            u64::from(size.tiles)
        };
        (n <= MAX_WALK).then_some(n as u32)
    }

    /// Where tile `t` is; None past the last tile.
    pub fn locate(&self, t: u32) -> Option<Loc> {
        if t >= self.total {
            return None;
        }
        if self.packed.packed_mips > 0 && t >= self.packed.start {
            return Some(Loc::Packed {
                i: t - self.packed.start,
            });
        }
        // the standard subresource holding it (their starts ascend)
        let k = self
            .std
            .partition_point(|&i| self.subs[i as usize].is_some_and(|s| s.start <= t))
            .checked_sub(1)?;
        let i = self.std[k] as usize;
        let s = self.subs[i]?;
        let off = t - s.start;
        (off < s.w * s.h).then_some(Loc::Standard {
            level: i as u32 % self.mips,
            slice: i as u32 / self.mips,
            x: off % s.w,
            y: off / s.w,
        })
    }
}

/// D3D12_TILE_RANGE_FLAGS of one range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeFlag {
    None,
    Null,
    Skip,
    ReuseSingle,
}

impl RangeFlag {
    /// The API value (NONE 0, NULL 1, SKIP 2, REUSE_SINGLE_TILE 4); None for anything else.
    pub fn from_bits(v: u32) -> Option<RangeFlag> {
        match v {
            0 => Some(RangeFlag::None),
            1 => Some(RangeFlag::Null),
            2 => Some(RangeFlag::Skip),
            4 => Some(RangeFlag::ReuseSingle),
            _ => None,
        }
    }
}

/// One heap range of UpdateTileMappings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub flag: RangeFlag,
    /// First heap tile.
    pub offset: u32,
    /// Tiles in the range (`u32::MAX` when the app passed no counts: one endless range).
    pub count: u32,
}

/// A tile's mapping: heap pool `pool` (the executor's id for a heap's tile memory; 0 is
/// unmapped) at heap tile `tile`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Entry {
    pub pool: u32,
    pub tile: u32,
}

impl Entry {
    pub const UNMAPPED: Entry = Entry { pool: 0, tile: 0 };

    pub fn mapped(&self) -> bool {
        self.pool != 0
    }
}

/// Tiles along X in one row of one standard subresource, mapped to consecutive heap tiles of
/// one pool from `heap_tile` (or unmapped: pool 0, [`UNMAPPED_TILE`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub pool: u32,
    pub level: u32,
    pub slice: u32,
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub heap_tile: u32,
}

/// Why a mapping call is refused whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapError {
    /// A range maps tiles and the call names no heap.
    NoHeap,
    /// A heap tile at or past the heap's end.
    HeapRange,
    /// A range flag D3D12 does not define.
    Flag,
    /// More than [`MAX_WALK`] tiles to walk.
    TooLarge,
    /// CopyTileMappings: a source or destination tile outside its resource.
    Coordinates,
}

/// The heap an UpdateTileMappings call names: its pool id and size in tiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeapRef {
    pub pool: u32,
    pub tiles: u32,
}

/// A reserved texture's mappings (all unmapped at creation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    e: Vec<Entry>,
}

impl Table {
    pub fn new(t: &Tiling) -> Table {
        Table {
            e: vec![Entry::UNMAPPED; t.total as usize],
        }
    }

    pub fn get(&self, tile: u32) -> Option<Entry> {
        self.e.get(tile as usize).copied()
    }

    /// UpdateTileMappings: walks `regions` against `ranges` (each region's tiles take the
    /// ranges' tiles in order), applies the result and returns the runs that changed, standard
    /// tiles only (packed tiles are kept in the table; the executor backs the tail itself).
    /// Nothing changes when it fails.
    pub fn update(
        &mut self,
        t: &Tiling,
        regions: &[(Coord, RegionSize)],
        ranges: &[Range],
        heap: Option<HeapRef>,
    ) -> Result<Vec<Run>, MapError> {
        let mut walked: u64 = 0;
        for (_, s) in regions {
            walked += u64::from(Tiling::region_len(*s).ok_or(MapError::TooLarge)?);
        }
        // a call walks each of the resource's tiles about once (twice: room for a remap in
        // the same call); more is a hostile count, refused before the change list grows
        if walked > MAX_WALK.min(2 * u64::from(t.total)) {
            return Err(MapError::TooLarge);
        }
        let mut changes: Vec<(u32, Entry)> = Vec::new();
        let (mut ri, mut rt) = (0usize, 0u32);
        'regions: for &(c, size) in regions {
            let n = Tiling::region_len(size)
                .filter(|&n| n <= t.total)
                .ok_or(MapError::TooLarge)?;
            for i in 0..n {
                // the next range with tiles left (a zero-length range is passed over)
                while ri < ranges.len() && rt >= ranges[ri].count {
                    ri += 1;
                    rt = 0;
                }
                let Some(r) = ranges.get(ri) else {
                    break 'regions;
                };
                let entry = match r.flag {
                    RangeFlag::Skip => None,
                    RangeFlag::Null => Some(Entry::UNMAPPED),
                    RangeFlag::None | RangeFlag::ReuseSingle => {
                        let h = heap.ok_or(MapError::NoHeap)?;
                        let tile = if r.flag == RangeFlag::ReuseSingle {
                            r.offset
                        } else {
                            r.offset.checked_add(rt).ok_or(MapError::HeapRange)?
                        };
                        if tile >= h.tiles || h.pool == 0 {
                            return Err(MapError::HeapRange);
                        }
                        Some(Entry { pool: h.pool, tile })
                    }
                };
                rt += 1;
                if let (Some(e), Some(tile)) = (entry, t.region_tile(c, size, i)) {
                    changes.push((tile, e));
                }
            }
        }
        Ok(self.apply(t, changes))
    }

    /// The mappings of a region (CopyTileMappings' source, read before the destination is
    /// written: the same resource may be both).
    pub fn read_region(
        &self,
        t: &Tiling,
        c: Coord,
        size: RegionSize,
    ) -> Result<Vec<Entry>, MapError> {
        let n = Tiling::region_len(size)
            .filter(|&n| n <= t.total)
            .ok_or(MapError::TooLarge)?;
        (0..n)
            .map(|i| {
                t.region_tile(c, size, i)
                    .and_then(|tile| self.get(tile))
                    .ok_or(MapError::Coordinates)
            })
            .collect()
    }

    /// CopyTileMappings' destination: the region's tiles take `src` in order (one entry per
    /// region tile, from [`Self::read_region`]). Returns the changed runs.
    pub fn write_region(
        &mut self,
        t: &Tiling,
        c: Coord,
        size: RegionSize,
        src: &[Entry],
    ) -> Result<Vec<Run>, MapError> {
        let n = Tiling::region_len(size)
            .filter(|&n| n <= t.total)
            .ok_or(MapError::TooLarge)?;
        if src.len() != n as usize {
            return Err(MapError::Coordinates);
        }
        let changes = (0..n)
            .map(|i| {
                t.region_tile(c, size, i)
                    .map(|tile| (tile, src[i as usize]))
                    .ok_or(MapError::Coordinates)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(self.apply(t, changes))
    }

    /// Applies `changes` (later ones win) and returns the runs of the standard tiles they set.
    fn apply(&mut self, t: &Tiling, mut changes: Vec<(u32, Entry)>) -> Vec<Run> {
        // stable: equal tiles keep call order, so the last of each wins below
        changes.sort_by_key(|&(tile, _)| tile);
        let mut tiles: Vec<u32> = Vec::with_capacity(changes.len());
        for (i, &(tile, e)) in changes.iter().enumerate() {
            if changes.get(i + 1).is_some_and(|n| n.0 == tile) {
                continue;
            }
            if let Some(slot) = self.e.get_mut(tile as usize) {
                *slot = e;
                tiles.push(tile);
            }
        }
        self.runs(t, &tiles)
    }

    /// Runs covering `tiles` (ascending, distinct) as they are now mapped.
    fn runs(&self, t: &Tiling, tiles: &[u32]) -> Vec<Run> {
        let mut out: Vec<Run> = Vec::new();
        let mut last: Option<u32> = None;
        for &tile in tiles {
            let Some(Loc::Standard { level, slice, x, y }) = t.locate(tile) else {
                continue;
            };
            let e = self.e[tile as usize];
            let heap_tile = if e.mapped() { e.tile } else { UNMAPPED_TILE };
            if let (Some(r), Some(prev)) = (out.last_mut(), last)
                && prev + 1 == tile
                && r.level == level
                && r.slice == slice
                && r.y == y
                && r.x + r.w == x
                && r.pool == e.pool
                && (heap_tile == UNMAPPED_TILE && r.heap_tile == UNMAPPED_TILE
                    || r.heap_tile != UNMAPPED_TILE
                        && r.heap_tile.checked_add(r.w) == Some(heap_tile))
            {
                r.w += 1;
            } else {
                out.push(Run {
                    pool: e.pool,
                    level,
                    slice,
                    x,
                    y,
                    w: 1,
                    heap_tile,
                });
            }
            last = Some(tile);
        }
        out
    }
}

/// One tile of a CopyTiles region: the texel box of subresource `sub` it covers and its
/// 64 KiB slot in the buffer (`index` x [`TILE_BYTES`] after the start offset). Packed tiles
/// have no box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileCopy {
    pub index: u32,
    pub sub: u32,
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// CopyTiles' standard tiles in buffer order, and the number of packed tiles it skipped.
pub fn copy_tiles(
    t: &Tiling,
    c: Coord,
    size: RegionSize,
) -> Result<(Vec<TileCopy>, u32), MapError> {
    let n = Tiling::region_len(size).ok_or(MapError::TooLarge)?;
    let mut out = Vec::new();
    let mut packed = 0;
    for i in 0..n {
        match t.region_tile(c, size, i).and_then(|tile| t.locate(tile)) {
            Some(Loc::Standard { level, slice, x, y }) => out.push(TileCopy {
                index: i,
                sub: level + slice * t.mips,
                x: x * t.shape.w,
                y: y * t.shape.h,
                w: t.shape.w,
                h: t.shape.h,
            }),
            Some(Loc::Packed { .. }) => packed += 1,
            None => return Err(MapError::Coordinates),
        }
    }
    Ok((out, packed))
}

#[cfg(test)]
mod tests;
