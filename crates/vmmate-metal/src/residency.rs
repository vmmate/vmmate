//! MTLResidencySet (macOS 15+): the resources a bindless heap names stay resident for every
//! command buffer of the queues the set is attached to, without a `useResource` per encoder
//! (MoltenVK's cost; d3d12.md 12.18). Allocations are added and removed in batches; `commit`
//! publishes them (the GPU sees the committed state of a set when a command buffer starts).

use crate::buffer::Buffer;
use crate::draw::Queue;
use crate::texture::Texture;
use crate::{Device, Id, Pool, Sel};

/// A residency set.
pub struct ResidencySet(Id);
owned!(ResidencySet);

impl Device {
    /// A residency set with room for `capacity` allocations up front (it grows).
    pub fn new_residency_set(&self, capacity: usize) -> Result<ResidencySet, String> {
        let _pool = Pool::new();
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
        let new_set = msg!(unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id);
        // SAFETY: `new` returns a +1 descriptor released below; setInitialCapacity: takes an
        // NSUInteger; newResidencySetWithDescriptor:error: returns +1 or nil with an
        // autoreleased error (drained by `_pool`).
        let raw = unsafe {
            let d = get(class!("MTLResidencySetDescriptor"), sel!("new"));
            if d.is_null() {
                return Err("MTLResidencySetDescriptor unavailable (macOS 15+)".into());
            }
            set(d, sel!("setInitialCapacity:"), capacity);
            let mut err: Id = std::ptr::null_mut();
            let r = new_set(
                self.raw(),
                sel!("newResidencySetWithDescriptor:error:"),
                d,
                &mut err,
            );
            crate::release(d);
            r
        };
        if raw.is_null() {
            return Err("newResidencySetWithDescriptor failed".into());
        }
        Ok(ResidencySet(raw))
    }
}

impl ResidencySet {
    /// Takes ownership of a retained `MTLResidencySet` (non-null).
    pub(crate) fn from_retained(raw: Id) -> Self {
        ResidencySet(raw)
    }

    fn send(&self, sel: Sel, alloc: Id) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: add/removeAllocation: take a live MTLAllocation (buffers, textures, heaps
        // are); the set retains what it holds.
        unsafe { f(self.0, sel, alloc) }
    }

    pub fn add_buffer(&self, b: &Buffer) {
        self.send(sel!("addAllocation:"), b.raw());
    }

    pub fn add_texture(&self, t: &Texture) {
        self.send(sel!("addAllocation:"), t.raw());
    }

    pub fn remove_buffer(&self, b: &Buffer) {
        self.send(sel!("removeAllocation:"), b.raw());
    }

    /// A placement heap (its tiles, which sparse textures map, stay resident).
    pub fn add_heap(&self, h: &crate::Heap) {
        self.send(sel!("addAllocation:"), h.raw());
    }

    pub fn remove_heap(&self, h: &crate::Heap) {
        self.send(sel!("removeAllocation:"), h.raw());
    }

    pub fn remove_texture(&self, t: &Texture) {
        self.send(sel!("removeAllocation:"), t.raw());
    }

    /// Allocations in the set (committed or not).
    pub fn count(&self) -> usize {
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
        // SAFETY: -[MTLResidencySet allocationCount].
        unsafe { f(self.0, sel!("allocationCount")) }
    }

    /// Publishes the adds and removes made since the last commit.
    pub fn commit(&self) {
        let f = msg!(unsafe extern "C" fn(Id, Sel));
        // SAFETY: -[MTLResidencySet commit].
        unsafe { f(self.0, sel!("commit")) }
    }
}

impl Queue {
    /// Every command buffer of this queue keeps `set`'s committed allocations resident.
    pub fn add_residency_set(&self, set: &ResidencySet) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: -[MTLCommandQueue addResidencySet:] with a live set (the queue retains it).
        unsafe { f(self.raw(), sel!("addResidencySet:"), set.0) }
    }

    pub fn remove_residency_set(&self, set: &ResidencySet) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: -[MTLCommandQueue removeResidencySet:].
        unsafe { f(self.raw(), sel!("removeResidencySet:"), set.0) }
    }
}

#[cfg(test)]
mod tests {
    use crate::{Device, Pool, StorageMode, TextureUsage};

    #[test]
    fn residency_set_adds_commits_and_removes() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let q = dev.new_queue().unwrap();
        let s = dev.new_residency_set(16).unwrap();
        let b = dev.new_buffer(256).unwrap();
        let t = dev
            .new_texture_2d(
                crate::PixelFormat::Rgba8Unorm,
                4,
                4,
                TextureUsage::SHADER_READ,
                StorageMode::Private,
            )
            .unwrap();
        s.add_buffer(&b);
        s.add_texture(&t);
        s.add_buffer(&b);
        assert_eq!(s.count(), 2, "an allocation is in a set once");
        s.commit();
        q.add_residency_set(&s);
        let mut cb = q.command_buffer();
        cb.commit();
        cb.wait().unwrap();
        s.remove_texture(&t);
        s.commit();
        assert_eq!(s.count(), 1);
        q.remove_residency_set(&s);
    }
}
