//! Zero-copy dynamic constant-buffer sub-allocation ring (`VMMATE_D3D_DYNCB_RING`,
//! protocol 1.41 `MINOR_CB_RANGE_SIZE`).
//!
//! Inspired by DXMT's `RingBumpState` (`src/dxmt/dxmt_ring_bump_allocator.hpp:167-230`) and
//! `DynamicBuffer::nextSuballocation` (`src/dxmt/dxmt_dynamic.cpp:66-71`,
//! `src/d3d11/d3d11_context_imm.cpp:118-180`), adapted to vmmate's SPSC ring + `Ext::BufferMemory`
//! architecture:
//! - Per-device 4 MiB page-aligned slabs (256 × 16 KiB Apple Silicon pages), capped at
//!   [`MAX_SLABS`] (64 MiB on 64-bit, 16 MiB on 32-bit). Each slab is registered once with the
//!   executor via `Cmd::CreateBuffer` + `Ext::BufferMemory` (one no-copy `MTLBuffer`).
//! - `Map(WRITE_DISCARD)` bump-allocates a 256-byte-aligned slice from the active slab so the
//!   game writes directly into shared GPU memory and `Unmap` is a no-op (zero copies, zero
//!   `SetConstantBytes`, zero `UpdateSubresource`).
//! - `Map(WRITE_NO_OVERWRITE)` returns the entry's current slice without advancing the cursor.
//! - A slab is reused only when `pinned == 0 && mapped == 0 && retire_fence <= completed_fence`.
//!   When rolling off a full slab, unmapped live entries still pointing into it are eagerly
//!   relocated to the new active slab so the old slab unpins immediately and recycles after a
//!   single fence.

use crate::fasthash::FastMap;
use crate::recorder::Mapping;

/// Default slab size: 4 MiB (256 × 16 KiB pages, multiple of `BUFFER_MEMORY_ALIGN`).
pub const SLAB_BYTES: usize = 4 << 20;
/// Sub-allocation offset alignment: 256 bytes (D3D11.1 16-constant units, universal Metal CB
/// offset alignment, and 2 × 128 B Apple Silicon cache lines).
pub const SLICE_ALIGN: u32 = 256;
/// Largest dynamic constant buffer eligible for the ring (D3D11 max CB size: 4096 float4s).
pub const MAX_CB_BYTES: u32 = 64 << 10;
/// Maximum slabs kept per device (64 MiB on 64-bit, 16 MiB on 32-bit).
pub const MAX_SLABS: usize = if cfg!(target_pointer_width = "32") {
    4
} else {
    16
};

/// Outcome of [`super::Recorder::map_dyncb`].
#[derive(Debug, PartialEq, Eq)]
pub enum MapResult {
    /// Fast path: mapped directly into a slab slice (`Unmap` is a no-op).
    Mapped(*mut u8),
    /// Buffer was materialized out of the ring (now or earlier): the caller must copy these
    /// bytes into the COM buffer shadow (`b.data`, after releasing the recorder lock) before
    /// falling through to `map_shadow`.
    SyncShadow(Vec<u8>),
    /// Buffer is not ring-backed and has no pending shadow sync.
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Slice {
    pub slab_idx: usize,
    pub slab_id: u32,
    pub offset: u32,
    pub size: u32,
}

pub(super) struct Slab {
    pub id: u32,
    pub mem: Mapping,
    pub cursor: u32,
    /// Highest `work_fence()` of any recorded GPU work that may still read this slab.
    pub retire_fence: u64,
    /// Number of live [`Entry`] buffers whose `cur` slice currently points into this slab.
    pub pinned: u32,
    /// Number of currently CPU-mapped entries pointing into this slab (never recycle while > 0).
    pub mapped: u32,
}

impl Drop for Slab {
    fn drop(&mut self) {
        crate::retire2::sub(crate::retire2::Kind::Dyn, self.mem.len());
    }
}

pub(super) struct Entry {
    pub byte_width: u32,
    pub cur: Option<Slice>,
    pub mapped: bool,
    pub version: u64,
}

/// Per-device dynamic constant-buffer slab ring owned by [`super::Recorder`].
pub(super) struct DynCbRing {
    pub slabs: Vec<Slab>,
    pub active: Option<usize>,
    pub entries: FastMap<u32, Entry>,
    /// Latest bytes of entries materialized out of the ring, kept until the COM shadow (`b.data`)
    /// absorbs them on the next legacy `Map` (or until `Destroy`).
    pub materialized_shadow: FastMap<u32, Vec<u8>>,
    pub slab_bytes: usize,
    pub max_slabs: usize,
    pub slices: u64,
    pub slabs_made: u64,
    pub slabs_reused: u64,
    pub waits: u64,
    pub fallbacks: u64,
}

impl Default for DynCbRing {
    fn default() -> Self {
        Self {
            slabs: Vec::new(),
            active: None,
            entries: FastMap::default(),
            materialized_shadow: FastMap::default(),
            slab_bytes: SLAB_BYTES,
            max_slabs: MAX_SLABS,
            slices: 0,
            slabs_made: 0,
            slabs_reused: 0,
            waits: 0,
            fallbacks: 0,
        }
    }
}

impl DynCbRing {
    pub fn register(&mut self, id: u32, byte_width: u32) {
        self.entries.insert(
            id,
            Entry {
                byte_width,
                cur: None,
                mapped: false,
                version: 0,
            },
        );
    }

    pub fn contains(&self, id: u32) -> bool {
        self.entries.contains_key(&id)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Current slice `(slab_id, offset, byte_width, version)` if mapped at least once.
    pub fn slice_of(&self, id: u32) -> Option<(u32, u32, u32, u64)> {
        let e = self.entries.get(&id)?;
        let s = e.cur?;
        Some((s.slab_id, s.offset, e.byte_width, e.version))
    }

    /// Raw pointer to `slice` inside its slab's `Mapping`.
    pub fn slice_ptr(&self, slice: Slice) -> *mut u8 {
        // SAFETY: `slice.offset + slice.size <= slab.mem.len()` is maintained by allocation.
        unsafe {
            self.slabs[slice.slab_idx]
                .mem
                .as_ptr()
                .add(slice.offset as usize)
        }
    }

    /// Copies the current slice bytes of `id` out (for `materialize` or `NO_OVERWRITE` fallback).
    pub fn copy_out(&self, id: u32) -> Option<Vec<u8>> {
        let e = self.entries.get(&id)?;
        let s = e.cur?;
        let ptr = self.slice_ptr(s);
        // SAFETY: `s.offset + e.byte_width <= slab.mem.len()`; caller holds the recorder lock.
        let bytes = unsafe { std::slice::from_raw_parts(ptr, e.byte_width as usize) };
        Some(bytes.to_vec())
    }

    /// Removes `id` from the ring, unpinning its slab and bumping its retire fence.
    /// Returns the removed `Slice` if it had one.
    pub fn remove(&mut self, id: u32, work_fence: u64) -> Option<Slice> {
        let e = self.entries.remove(&id)?;
        let s = e.cur?;
        let slab = &mut self.slabs[s.slab_idx];
        slab.pinned = slab.pinned.saturating_sub(1);
        if e.mapped {
            slab.mapped = slab.mapped.saturating_sub(1);
        }
        slab.retire_fence = slab.retire_fence.max(work_fence);
        Some(s)
    }

    /// Detaches the current slice of `id` (before `WRITE_DISCARD` allocates a fresh one),
    /// unpinning its slab and bumping `retire_fence`. Returns `(byte_width, old_slice)`.
    pub fn detach_slice(&mut self, id: u32, work_fence: u64) -> Option<(u32, Option<Slice>)> {
        let e = self.entries.get_mut(&id)?;
        let old = e.cur.take();
        if let Some(old) = old {
            let slab = &mut self.slabs[old.slab_idx];
            slab.pinned = slab.pinned.saturating_sub(1);
            if e.mapped {
                slab.mapped = slab.mapped.saturating_sub(1);
                e.mapped = false;
            }
            slab.retire_fence = slab.retire_fence.max(work_fence);
        }
        Some((e.byte_width, old))
    }

    /// Tries to bump-allocate a `byte_width` slice from the currently active slab.
    pub fn try_bump_active(&mut self, byte_width: u32) -> Option<Slice> {
        let idx = self.active?;
        let stride = byte_width.max(1).next_multiple_of(SLICE_ALIGN);
        let slab = &mut self.slabs[idx];
        let offset = slab.cursor.next_multiple_of(SLICE_ALIGN);
        let end = offset.checked_add(stride)?;
        if end as usize > slab.mem.len() {
            return None;
        }
        slab.cursor = end;
        self.slices += 1;
        Some(Slice {
            slab_idx: idx,
            slab_id: slab.id,
            offset,
            size: byte_width,
        })
    }

    /// Finds a non-active slab that has no pinned or mapped entries and whose retire fence
    /// has completed.
    pub fn find_ready_slab(&self, completed: u64, min_bytes: usize) -> Option<usize> {
        self.slabs.iter().enumerate().find_map(|(i, s)| {
            (Some(i) != self.active
                && s.pinned == 0
                && s.mapped == 0
                && s.retire_fence <= completed
                && s.mem.len() >= min_bytes)
                .then_some(i)
        })
    }

    /// Picks the best non-active unmapped slab to wait on when at `max_slabs`:
    /// prefers `pinned == 0`, then smallest `retire_fence`.
    pub fn pick_wait_victim(&self, min_bytes: usize) -> Option<usize> {
        self.slabs
            .iter()
            .enumerate()
            .filter(|&(i, s)| Some(i) != self.active && s.mapped == 0 && s.mem.len() >= min_bytes)
            .min_by_key(|&(_, s)| (s.pinned > 0, s.retire_fence))
            .map(|(i, _)| i)
    }

    /// Lists entry IDs pinned on `slab_idx` that are NOT currently mapped.
    pub fn unmapped_pinned_on(&self, slab_idx: usize) -> Vec<u32> {
        self.entries
            .iter()
            .filter_map(|(&id, e)| {
                (!e.mapped && e.cur.is_some_and(|s| s.slab_idx == slab_idx)).then_some(id)
            })
            .collect()
    }

    /// Lists all entry IDs that currently have an allocated slab slice.
    pub fn live_entry_ids(&self) -> Vec<u32> {
        self.entries
            .iter()
            .filter_map(|(&id, e)| e.cur.is_some().then_some(id))
            .collect()
    }

    /// Relocates unmapped entry `id` from its old slab onto the current active slab (if it
    /// fits). Returns `true` if relocated (caller must mark CB slots bound to `id` dirty).
    pub fn relocate_to_active(&mut self, id: u32, work_fence: u64) -> bool {
        let Some(e) = self.entries.get(&id) else {
            return false;
        };
        if e.mapped {
            return false;
        }
        let Some(old) = e.cur else {
            return false;
        };
        if Some(old.slab_idx) == self.active {
            return false;
        }
        let byte_width = e.byte_width;
        let Some(new_slice) = self.try_bump_active(byte_width) else {
            return false;
        };
        let src = self.slice_ptr(old);
        let dst = self.slice_ptr(new_slice);
        // SAFETY: `old` and `new_slice` live on distinct slabs, both valid for `byte_width` bytes.
        unsafe { std::ptr::copy_nonoverlapping(src, dst, byte_width as usize) };
        let old_slab = &mut self.slabs[old.slab_idx];
        old_slab.pinned = old_slab.pinned.saturating_sub(1);
        old_slab.retire_fence = old_slab.retire_fence.max(work_fence);
        self.slabs[new_slice.slab_idx].pinned += 1;
        if let Some(e) = self.entries.get_mut(&id) {
            e.cur = Some(new_slice);
            e.version += 1;
        }
        true
    }
}
