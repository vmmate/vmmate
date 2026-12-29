//! Metal 4 placement sparse textures (macOS 26+; docs/designs/d3d12-tiled.md §4.2): a texture
//! with no memory of its own whose tiles map to tiles of a placement heap, remapped on an
//! `MTL4CommandQueue` (`updateTextureMappings:heap:operations:count:`). D3D12 reserved
//! resources are this model (tiles of an `ID3D12Heap` at offsets the app picks); classic
//! sparse heaps have no offsets. Every query is probed at run time (`respondsToSelector:`),
//! never assumed from the SDK we build with.

use crate::heap::Heap;
use crate::residency::ResidencySet;
use crate::sampler::responds;
use crate::texture::{PixelFormat, StorageMode, Texture, TextureDesc, TextureType};
use crate::{Device, Id, Pool, Sel, SharedEvent};

/// MTLSparsePageSize.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SparsePage {
    K16 = 101,
    K64 = 102,
    K256 = 103,
}

impl SparsePage {
    pub fn bytes(self) -> u64 {
        match self {
            SparsePage::K16 => 16 << 10,
            SparsePage::K64 => 64 << 10,
            SparsePage::K256 => 256 << 10,
        }
    }
}

/// MTLSize.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Size([usize; 3]);

/// MTLRegion.
#[repr(C)]
#[derive(Clone, Copy)]
struct Region {
    origin: [usize; 3],
    size: [usize; 3],
}

/// MTL4UpdateSparseTextureMappingOperation.
#[repr(C)]
#[derive(Clone, Copy)]
struct UpdateOp {
    /// MTLSparseTextureMappingMode: Map 0, Unmap 1.
    mode: usize,
    region: Region,
    level: usize,
    slice: usize,
    heap_offset: usize,
}

/// One mapping update: `w` x `h` Metal tiles from (`x`, `y`) of `level` / `slice`, backed
/// by consecutive heap tiles (X, then Y) from `heap_offset` (in tiles of the texture's page
/// size), or unmapped (None).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileMap {
    pub level: u32,
    pub slice: u32,
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub heap_offset: Option<u64>,
}

impl Device {
    /// The device runs placement sparse textures: `supportsPlacementSparse` (macOS 26.4+)
    /// and an `MTL4CommandQueue` to map them. False where either selector is missing.
    pub fn supports_placement_sparse(&self) -> bool {
        if !responds(self.raw(), sel!("supportsPlacementSparse"))
            || !responds(self.raw(), sel!("newMTL4CommandQueue"))
        {
            return false;
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> bool);
        // SAFETY: the device responds to the BOOL property getter (checked above).
        unsafe { f(self.raw(), sel!("supportsPlacementSparse")) }
    }

    /// Metal's sparse tile of `format` at `page` in pixels (width, height, depth);
    /// (0, 0, 0) when the device has no answer.
    pub fn sparse_tile_size(
        &self,
        ty: TextureType,
        format: PixelFormat,
        samples: u32,
        page: SparsePage,
    ) -> (u32, u32, u32) {
        let s = sel!("sparseTileSizeWithTextureType:pixelFormat:sampleCount:sparsePageSize:");
        if !responds(self.raw(), s) {
            return (0, 0, 0);
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, usize, usize, usize, isize) -> Size);
        // SAFETY: the device responds (checked above); enum values and an MTLSize returned
        // by value (indirectly through x8 on arm64, which the signature describes).
        let Size(v) = unsafe {
            f(
                self.raw(),
                s,
                ty as usize,
                format as usize,
                samples as usize,
                page as isize,
            )
        };
        let c = |v: usize| u32::try_from(v).unwrap_or(0);
        (c(v[0]), c(v[1]), c(v[2]))
    }

    /// A placement sparse texture made from `d` (private storage) with tiles of `page`:
    /// no memory until [`TileQueue::update_mappings`] maps it.
    pub fn new_placement_sparse_texture(
        &self,
        d: &TextureDesc,
        page: SparsePage,
    ) -> Result<Texture, String> {
        if d.storage != StorageMode::Private {
            return Err("placement sparse textures need private storage".into());
        }
        let _pool = Pool::new();
        let desc = crate::texture::descriptor(d)?;
        if !responds(desc, sel!("setPlacementSparsePageSize:")) {
            crate::release(desc);
            return Err("placement sparse textures need macOS 26".into());
        }
        let set = msg!(unsafe extern "C" fn(Id, Sel, isize));
        let new_tex = msg!(unsafe extern "C" fn(Id, Sel, Id) -> Id);
        // SAFETY: `desc` is a +1 descriptor (released here) that responds to the setter;
        // newTextureWithDescriptor: returns +1 or nil.
        let t = unsafe {
            set(desc, sel!("setPlacementSparsePageSize:"), page as isize);
            let t = new_tex(self.raw(), sel!("newTextureWithDescriptor:"), desc);
            crate::release(desc);
            t
        };
        if t.is_null() {
            return Err(format!("placement sparse texture {d:?} ({page:?}) failed"));
        }
        let mut tex = Texture::wrap_new(t, d, None);
        tex.sparse = true;
        Ok(tex)
    }

    /// The queue that maps placement sparse textures.
    pub fn new_tile_queue(&self) -> Result<TileQueue, String> {
        if !responds(self.raw(), sel!("newMTL4CommandQueue")) {
            return Err("no MTL4CommandQueue (macOS 26+)".into());
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        // SAFETY: the device responds (checked above); newMTL4CommandQueue returns +1 or nil.
        let q = unsafe { f(self.raw(), sel!("newMTL4CommandQueue")) };
        if q.is_null() {
            return Err("newMTL4CommandQueue failed".into());
        }
        Ok(TileQueue(q))
    }
}

impl Texture {
    /// A sparse texture's tail: (first level in Metal's mip tail, the tail's bytes per slice);
    /// (levels, 0) when it has none.
    pub fn sparse_tail(&self) -> (u32, u64) {
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
        // SAFETY: plain NSUInteger property getters of a live MTLTexture (macOS 11+).
        let (first, bytes) = unsafe {
            (
                f(self.raw(), sel!("firstMipmapInTail")),
                f(self.raw(), sel!("tailSizeInBytes")),
            )
        };
        let first = u32::try_from(first).unwrap_or(u32::MAX).min(self.levels());
        (first, bytes as u64)
    }
}

/// An `MTL4CommandQueue` used only for mapping updates and the events that order them.
pub struct TileQueue(Id);
owned!(TileQueue);

impl TileQueue {
    /// Maps or unmaps tiles of placement sparse texture `tex` to tiles of `heap` in queue order
    /// (operations in slice order). A map without `heap` is refused; regions are the
    /// caller's to validate against the texture's tile grid.
    pub fn update_mappings(
        &self,
        tex: &Texture,
        heap: Option<&Heap>,
        maps: &[TileMap],
    ) -> Result<(), String> {
        if !tex.is_sparse() {
            return Err("mapping a texture that is not placement sparse".into());
        }
        if maps.is_empty() {
            return Ok(());
        }
        if heap.is_none() && maps.iter().any(|m| m.heap_offset.is_some()) {
            return Err("mapping tiles without a heap".into());
        }
        let ops: Vec<UpdateOp> = maps
            .iter()
            .map(|m| UpdateOp {
                mode: usize::from(m.heap_offset.is_none()),
                region: Region {
                    origin: [m.x as usize, m.y as usize, 0],
                    size: [m.w as usize, m.h as usize, 1],
                },
                level: m.level as usize,
                slice: m.slice as usize,
                heap_offset: m.heap_offset.unwrap_or(0) as usize,
            })
            .collect();
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, Id, *const UpdateOp, usize));
        // SAFETY: a live MTL4CommandQueue, a placement sparse texture (checked), a placement
        // heap or nil (only for unmaps, checked) and `ops.len()` operations that outlive the call.
        unsafe {
            f(
                self.0,
                sel!("updateTextureMappings:heap:operations:count:"),
                tex.raw(),
                heap.map_or(std::ptr::null_mut(), Heap::raw),
                ops.as_ptr(),
                ops.len(),
            )
        }
        Ok(())
    }

    /// Signals `event` with `value` once the queue's earlier operations are done.
    ///
    /// Stays a GPU signal even in hold mode ([`crate::hold`]): this queue only runs sparse tile
    /// mapping updates and runs no work of ours that can fail before the signal.
    pub fn signal(&self, event: &SharedEvent, value: u64) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, u64));
        // SAFETY: -[MTL4CommandQueue signalEvent:value:] with a live event.
        unsafe { f(self.0, sel!("signalEvent:value:"), event.raw(), value) };
        event.hand(value);
    }

    /// The queue's operations keep `set` resident.
    pub fn add_residency_set(&self, set: &ResidencySet) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: -[MTL4CommandQueue addResidencySet:] with a live set (the queue retains it).
        unsafe { f(self.0, sel!("addResidencySet:"), set.raw()) }
    }
}
