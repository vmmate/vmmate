//! MTLHeap of the placement type: resources at offsets the caller picks, so resources
//! placed over the same bytes alias (D3D12 placed resources in one `ID3D12Heap`). The heap
//! is created with hazard tracking on (checked after creation): Metal then orders work on
//! any of its resources against work on the others, which is what aliasing needs.

use crate::buffer::Buffer;
use crate::texture::{StorageMode, Texture, TextureDesc};
use crate::{Device, Id, Pool, Sel};

/// MTLHeapTypePlacement (Automatic 0, Placement 1, Sparse 2).
const PLACEMENT: usize = 1;
/// MTLHazardTrackingModeTracked.
const TRACKED: usize = 2;
/// MTLResourceStorageModeShift / MTLResourceHazardTrackingModeShift.
const STORAGE_SHIFT: usize = 4;

/// MTLSizeAndAlign.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SizeAndAlign {
    pub size: usize,
    pub align: usize,
}

/// A placement heap of `size` bytes in one storage mode.
pub struct Heap {
    raw: Id,
    size: usize,
    storage: StorageMode,
    /// The largest placement sparse page whose textures may map its tiles (None: none may).
    sparse: Option<crate::SparsePage>,
}

// SAFETY: MTLHeap is thread-safe per Apple's documentation.
unsafe impl Send for Heap {}
// SAFETY: as above.
unsafe impl Sync for Heap {}

impl Clone for Heap {
    /// Another +1 reference to the same MTLHeap.
    fn clone(&self) -> Heap {
        Heap {
            raw: crate::retain(self.raw),
            size: self.size,
            storage: self.storage,
            sparse: self.sparse,
        }
    }
}

impl Drop for Heap {
    fn drop(&mut self) {
        crate::release(self.raw);
    }
}

impl Device {
    /// A hazard-tracked placement heap of `size` bytes (resources in it use `storage`).
    pub fn new_placement_heap(&self, size: usize, storage: StorageMode) -> Result<Heap, String> {
        self.placement_heap(size, storage, None)
    }

    /// [`Device::new_placement_heap`] whose tiles placement sparse textures of pages up to
    /// `page` may map (`maxCompatiblePlacementSparsePageSize`, macOS 26+), private storage.
    pub fn new_tile_heap(&self, size: usize, page: crate::SparsePage) -> Result<Heap, String> {
        self.placement_heap(size, StorageMode::Private, Some(page))
    }

    fn placement_heap(
        &self,
        size: usize,
        storage: StorageMode,
        sparse: Option<crate::SparsePage>,
    ) -> Result<Heap, String> {
        if size == 0 {
            return Err("empty heap".into());
        }
        let _pool = Pool::new();
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        let get_u = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
        let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
        let new_heap = msg!(unsafe extern "C" fn(Id, Sel, Id) -> Id);
        // SAFETY: `new` returns a +1 descriptor released below; the setters take valid
        // NSUInteger enum values; newHeapWithDescriptor: returns +1 or nil.
        let raw = unsafe {
            let d = get(class!("MTLHeapDescriptor"), sel!("new"));
            set(d, sel!("setType:"), PLACEMENT);
            set(d, sel!("setSize:"), size);
            set(d, sel!("setStorageMode:"), storage as usize);
            set(d, sel!("setHazardTrackingMode:"), TRACKED);
            if let Some(page) = sparse {
                let s = sel!("setMaxCompatiblePlacementSparsePageSize:");
                if !crate::sampler::responds(d, s) {
                    crate::release(d);
                    return Err("placement sparse heaps need macOS 26".into());
                }
                set(d, s, page as usize);
            }
            let h = new_heap(self.raw(), sel!("newHeapWithDescriptor:"), d);
            crate::release(d);
            h
        };
        if raw.is_null() {
            return Err(format!("newHeap({size}, {storage:?}) failed"));
        }
        let heap = Heap {
            raw,
            size,
            storage,
            sparse,
        };
        // SAFETY: plain property getter of a live MTLHeap.
        let tracked = unsafe { get_u(raw, sel!("hazardTrackingMode")) };
        if tracked != TRACKED {
            return Err("placement heap without hazard tracking".into());
        }
        Ok(heap)
    }

    /// Size and alignment a texture made from `d` takes in a heap.
    pub fn heap_texture_size_and_align(&self, d: &TextureDesc) -> Result<SizeAndAlign, String> {
        let _pool = Pool::new();
        let desc = crate::texture::descriptor(d)?;
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id) -> SizeAndAlign);
        // SAFETY: `desc` is a +1 descriptor (released here); the method returns a struct.
        let sa = unsafe {
            let sa = f(
                self.raw(),
                sel!("heapTextureSizeAndAlignWithDescriptor:"),
                desc,
            );
            crate::release(desc);
            sa
        };
        Ok(sa)
    }

    /// Size and alignment a buffer of `len` bytes in `storage` takes in a heap.
    pub fn heap_buffer_size_and_align(&self, len: usize, storage: StorageMode) -> SizeAndAlign {
        let f = msg!(unsafe extern "C" fn(Id, Sel, usize, usize) -> SizeAndAlign);
        // SAFETY: plain query returning a struct.
        unsafe {
            f(
                self.raw(),
                sel!("heapBufferSizeAndAlignWithLength:options:"),
                len,
                (storage as usize) << STORAGE_SHIFT,
            )
        }
    }

    /// Bytes this device has allocated (`currentAllocatedSize`).
    pub fn current_allocated_size(&self) -> usize {
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
        // SAFETY: plain property getter.
        unsafe { f(self.raw(), sel!("currentAllocatedSize")) }
    }

    /// The largest buffer this device can allocate (`maxBufferLength`, bytes).
    pub fn max_buffer_length(&self) -> u64 {
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
        // SAFETY: plain NSUInteger property getter (macOS 10.14+).
        unsafe { f(self.raw(), sel!("maxBufferLength")) as u64 }
    }

    /// The memory this device can use without hurting performance
    /// (`recommendedMaxWorkingSetSize`, bytes).
    pub fn recommended_max_working_set_size(&self) -> u64 {
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> u64);
        // SAFETY: plain property getter (uint64_t).
        unsafe { f(self.raw(), sel!("recommendedMaxWorkingSetSize")) }
    }
}

impl Heap {
    pub fn raw(&self) -> Id {
        self.raw
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn storage(&self) -> StorageMode {
        self.storage
    }

    /// The largest placement sparse page it backs ([`Device::new_tile_heap`]), if any.
    pub fn sparse_page(&self) -> Option<crate::SparsePage> {
        self.sparse
    }

    /// Whether something of `sa` fits at `offset`: aligned, and inside the heap.
    fn fits(&self, sa: SizeAndAlign, offset: usize) -> Result<(), String> {
        if sa.size == 0
            || (sa.align != 0 && !offset.is_multiple_of(sa.align))
            || offset.checked_add(sa.size).is_none_or(|e| e > self.size)
        {
            return Err(format!(
                "{} bytes (align {}) at {offset} do not fit heap {}",
                sa.size, sa.align, self.size
            ));
        }
        Ok(())
    }

    /// A buffer of `len` bytes at `offset` of the heap made by `dev` (refused unless
    /// aligned and inside the heap as Metal sizes it).
    pub fn new_buffer(&self, dev: &Device, len: usize, offset: usize) -> Result<Buffer, String> {
        if len == 0 {
            return Err("zero-length buffer".into());
        }
        self.fits(dev.heap_buffer_size_and_align(len, self.storage), offset)?;
        let f = msg!(unsafe extern "C" fn(Id, Sel, usize, usize, usize) -> Id);
        // a Metal object creation reaching the driver (validation failures above are not)
        vmmate_bstats::unix::add(vmmate_bstats::col::IOKIT, 1);
        let t0 = crate::timing::start();
        // SAFETY: newBufferWithLength:options:offset: returns +1 or nil; the options name
        // the heap's own storage mode.
        let b = unsafe {
            f(
                self.raw,
                sel!("newBufferWithLength:options:offset:"),
                len,
                (self.storage as usize) << STORAGE_SHIFT,
                offset,
            )
        };
        crate::timing::created(t0);
        if b.is_null() {
            return Err(format!("heap newBuffer({len}) at {offset} failed"));
        }
        crate::buffer::count_created();
        Ok(Buffer::from_raw(b))
    }

    /// A texture made from `d` (whose storage must be the heap's) at `offset` of the heap
    /// made by `dev` (refused unless aligned and inside the heap as Metal sizes it).
    pub fn new_texture(
        &self,
        dev: &Device,
        d: &TextureDesc,
        offset: usize,
    ) -> Result<Texture, String> {
        if d.storage != self.storage {
            return Err("texture storage differs from the heap's".into());
        }
        let sa = dev.heap_texture_size_and_align(d)?;
        self.fits(sa, offset)?;
        let _pool = Pool::new();
        let desc = crate::texture::descriptor(d)?;
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, usize) -> Id);
        // a Metal object creation reaching the driver (validation failures above are not)
        vmmate_bstats::unix::add(vmmate_bstats::col::IOKIT, 1);
        let t0 = crate::timing::start();
        // SAFETY: `desc` is a +1 descriptor (released here); newTextureWithDescriptor:offset:
        // returns +1 or nil.
        let t = unsafe {
            let t = f(
                self.raw,
                sel!("newTextureWithDescriptor:offset:"),
                desc,
                offset,
            );
            crate::release(desc);
            t
        };
        crate::timing::created(t0);
        if t.is_null() {
            return Err(format!("heap newTexture {d:?} at {offset} failed"));
        }
        let mut tex = Texture::wrap_new(t, d, Some(self.clone()));
        tex.placement = Some((offset, sa.size));
        Ok(tex)
    }
}
