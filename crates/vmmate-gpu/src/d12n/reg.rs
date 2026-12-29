//! `Reg12`: the read-mostly mirror of D3D12-visible executor objects (plan §5.4, §13.2 M2, M3,
//! L2).
//!
//! The executor thread inserts an `Arc` for each object when it applies the object's Create
//! record; encoder workers only read, take `Arc`s and never touch the executor's `&mut` maps.
//! Lookups go through 16 shards of `RwLock<IdMap<…>>`; a list resolves each distinct id once
//! (the list encoder's cache, L2), so a shard lock is taken once per id per list, not per draw.
//!
//! Removal is deferred (M2): Destroy marks the entry with the executor's current encode epoch,
//! and [`Reg12::reap`] drops it once every encode job queued up to that epoch has finished, so a
//! list closed before the Destroy and encoded after it still resolves. A missing id at encode
//! makes the list invalid; nothing here panics on app input.
//!
//! Lock order (M3): Alloc12 → Reg12 shard; the VA lock and the shard locks are never held
//! together, and no lock here is held across a wait.
//!
//! Residency (executor contract): every buffer entry, query heaps (their results buffers) and
//! the dummy included, is in the device residency set (mtl4.rs `Residency12::add_buffer`)
//! before it is inserted, and leaves it only after its reap and the last commit holding it
//! completed. The list encoder names no other buffer than these and its data pages (the mock
//! encoder checks every call against that set).

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use super::enc::{Backend12, Raster};
use super::va::VaMap;
use crate::IdMap;
use crate::prewarm::BuildSlot;
use vmmate_dxbc::msl::root::RootLayout;

const SHARDS: usize = 16;

/// A destroyed entry waiting for its epoch: (epoch, id, entry).
type Doomed<B> = (u64, u32, Arc<Obj12<B>>);

/// An entry's key: its id and the address of this incarnation.
pub(crate) fn key<B: Backend12>(id: u32, o: &Arc<Obj12<B>>) -> (u32, usize) {
    (id, Arc::as_ptr(o).addr())
}

/// Destroyed entries not reaped yet, with the [`key`] of each (a buffer switch looks its
/// incarnation up there instead of scanning the list).
struct Graves<B: Backend12> {
    list: Vec<Doomed<B>>,
    keys: HashSet<(u32, usize)>,
}

/// A buffer and its pinned Metal address (`gpuAddress`).
pub(crate) struct Buf12<B: Backend12> {
    pub buf: B::Buffer,
    pub addr: u64,
    pub len: u64,
}

/// A texture and what copies and passes need to know about it.
pub(crate) struct Tex12<B: Backend12> {
    pub tex: B::Texture,
    pub width: u32,
    pub height: u32,
    /// Depth of a 3D texture, else 1.
    pub depth: u32,
    /// Array layers (6 per cube), else 1.
    pub layers: u32,
    pub mips: u32,
    pub samples: u32,
    /// Rows per block row (4 for block-compressed formats).
    pub block_h: u32,
    /// Texels per block column (4 for block-compressed formats).
    pub block_w: u32,
    /// Bytes per block (per texel when uncompressed).
    pub block_bytes: u32,
    pub is_depth: bool,
    pub has_stencil: bool,
}

impl<B: Backend12> Tex12<B> {
    /// (level, slice) of a D3D12 subresource index (planes beyond 0 are refused).
    pub(crate) fn sub(&self, sub: u32) -> Option<(u32, u32)> {
        let mips = self.mips.max(1);
        let (level, slice) = (sub % mips, sub / mips);
        (slice < self.layers.max(1)).then_some((level, slice))
    }

    /// The size of mip `level`.
    pub(crate) fn level_size(&self, level: u32) -> [u32; 3] {
        let d = |v: u32| (v >> level.min(31)).max(1);
        [d(self.width), d(self.height), d(self.depth)]
    }
}

/// What a view names.
pub(crate) enum ViewTarget<B: Backend12> {
    /// An RTV, DSV or texture UAV: the Metal texture (or texture view) and its subresource.
    Texture {
        tex: B::Texture,
        level: u32,
        slice: u32,
        /// Array slices (or 3D W-slices) the view covers; more than one falls back until layered
        /// rendering and range clears land.
        slices: u32,
        width: u32,
        height: u32,
        samples: u32,
        is_depth: bool,
        has_stencil: bool,
    },
    /// A buffer UAV: the buffer entry and the byte range.
    Buffer {
        buf: Arc<Obj12<B>>,
        offset: u64,
        len: u64,
    },
}

/// An RTV, DSV or UAV, with the resource it views (barrier and discard matching).
pub(crate) struct View12<B: Backend12> {
    pub resource: u32,
    pub target: ViewTarget<B>,
}

/// Static samplers a root-model PSO binds itself when it is set (vmmate-dxbc
/// `RootBindings::sampler_slots`; for DXIL every static sampler that is no `constexpr sampler`):
/// (Metal sampler index, `gpuResourceID`), and the sampler states that own the ids.
#[derive(Default)]
pub(crate) struct Samplers12 {
    pub slots: Vec<(u32, u64)>,
    pub keep: Vec<Arc<vmmate_metal::Sampler>>,
}

/// A graphics or mesh PSO, built by the prewarm workers.
pub(crate) struct GfxPso12<B: Backend12> {
    pub pso: B::RenderPso,
    pub ds: Option<B::DepthStencil>,
    pub raster: Raster,
    pub root_sig: u32,
    /// Mesh pipelines: threads per object and per mesh threadgroup.
    pub mesh: Option<([u32; 3], [u32; 3])>,
    /// Hull/domain shaders present (tessellation falls back).
    pub tess: bool,
    pub samplers: Samplers12,
}

/// A compute PSO.
pub(crate) struct ComputePso12<B: Backend12> {
    pub pso: B::ComputePso,
    pub threads: [u32; 3],
    pub root_sig: u32,
    pub samplers: Samplers12,
}

/// One root parameter's place in the root record (vmmate-dxil `RootParam`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RootSlot {
    Consts { offset: u32, num: u32 },
    View { offset: u32 },
    Table { offset: u32 },
}

/// A root signature's record layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RootSig12 {
    /// Record size in bytes (8-byte aligned parameters).
    pub len: u32,
    pub params: Vec<RootSlot>,
}

/// A shader-visible descriptor heap mirrored by dheap.rs (32-byte records).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Heap12 {
    pub addr: u64,
    pub count: u32,
    /// Bumped when the heap's storage moves.
    pub version: u64,
    /// False for heaps the front could not mirror (samplers over 2048): lists using them fall back (L6).
    pub mirrored: bool,
}

/// What an ExecuteIndirect command signature (sent inline with the record) does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IndirectKind {
    Draw,
    DrawIndexed,
    Dispatch,
    DispatchMesh,
    /// Root-changing or multi-argument signatures (the roots.rs fill route, S5).
    Complex,
}

/// A `Pso12` build's result: the `Gfx` or `Compute` entry, or why it failed.
pub(crate) type Built12<B> = Result<Arc<Obj12<B>>, Arc<str>>;

/// A root signature's msl layout (`vmmate_dxil::rootsig::from_pack`), or why it has none.
pub(crate) type Layout12 = Result<Arc<RootLayout>, Arc<str>>;

/// A `Pso12` pipeline state: its kind and root signature from the record, and the build the
/// prewarm workers fill (S3b's executor; a list waits for it at most the M3 budget).
pub(crate) struct PsoEntry12<B: Backend12> {
    /// `Pso12Desc::kind`: 0 graphics, 1 compute, 2 mesh.
    pub kind: u32,
    pub root_sig: u32,
    /// A mesh PSO with an amplification (object) shader: falls back (no probe has drawn one on
    /// an MTL4 encoder yet).
    pub amp: bool,
    /// The root signature's layout, taken at `Pso12` (the root signature may be released
    /// before the build runs).
    pub layout: Layout12,
    pub slot: BuildSlot<Built12<B>>,
}

/// One D3D12-visible executor object.
pub(crate) enum Obj12<B: Backend12> {
    Buffer(Buf12<B>),
    Texture(Tex12<B>),
    View(View12<B>),
    Gfx(GfxPso12<B>),
    Compute(ComputePso12<B>),
    RootSig(RootSig12),
    Heap(Heap12),
    /// A `Pso12` id: the list encoder resolves it to the built `Gfx`/`Compute` entry.
    Pso(PsoEntry12<B>),
}

/// The executor's own kernels for one device, built once (S5).
pub(crate) struct Kernels12<B: Backend12> {
    /// [`super::list::predicate::PREDICATE_MSL`]'s `vmm_predicate`, dispatched with
    /// [`super::list::predicate::PREDICATE_THREADS`] threads per group.
    pub predicate: B::ComputePso,
    /// [`super::list::query::QUERY_MSL`]'s `vmm_binary`, dispatched with
    /// [`super::list::query::BINARY_THREADS`] threads per group.
    pub binary: B::ComputePso,
    /// [`super::list::query::QUERY_MSL`]'s `vmm_ticks` (counter heap ticks to the front's unit),
    /// dispatched like `binary`.
    pub ticks: B::ComputePso,
}

/// See the module docs.
pub(crate) struct Reg12<B: Backend12> {
    shards: [RwLock<IdMap<Arc<Obj12<B>>>>; SHARDS],
    va: RwLock<VaMap<Obj12<B>>>,
    /// A zeroed buffer bound for unmapped VAs (L4): reads return 0, a missed write lands here.
    dummy: Arc<Obj12<B>>,
    /// (epoch, id, entry) of destroyed objects not reaped yet.
    doomed: Mutex<Graves<B>>,
    /// None until the executor built them: predication then goes to the replay.
    kernels: OnceLock<Kernels12<B>>,
    /// Bumped after every change that can alter how an id or VA already resolved (S3b): a list
    /// encoded ahead against an older value is encoded again at Execute12. Writers change the
    /// maps first and bump second, so a worker that saw the new value saw the new maps.
    version: AtomicU64,
    /// What each version changed, the last [`CHANGES`] rows (executor thread only).
    changes: Mutex<Changes12>,
}

/// [`Reg12`]'s change log: rows in version order, and the newest version a trimmed row had
/// (every row of a later version is still in `rows`).
#[derive(Default)]
struct Changes12 {
    rows: VecDeque<(u64, Change12)>,
    floor: u64,
}

/// Rows of [`Reg12`]'s change log: an encode older than the log is encoded again.
const CHANGES: usize = 1024;

/// One change a version bump records.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Change12 {
    /// The entry at this address was replaced, moved or removed.
    Obj(usize),
    /// A VA that read the dummy may resolve now.
    Grow,
    /// Anything may resolve differently.
    All,
}

fn shard(id: u32) -> usize {
    (id as usize) % SHARDS
}

impl<B: Backend12> Reg12<B> {
    pub(crate) fn new(dummy: Buf12<B>) -> Self {
        Reg12 {
            shards: std::array::from_fn(|_| RwLock::new(IdMap::default())),
            va: RwLock::new(VaMap::default()),
            dummy: Arc::new(Obj12::Buffer(dummy)),
            doomed: Mutex::new(Graves {
                list: Vec::new(),
                keys: HashSet::new(),
            }),
            kernels: OnceLock::new(),
            version: AtomicU64::new(0),
            changes: Mutex::new(Changes12::default()),
        }
    }

    /// The version (see the field): read before an encode ahead, compared at Execute12.
    pub(crate) fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    /// One new version and what it changed (after the maps changed).
    fn bump(&self, what: &[Change12]) {
        let mut log = self.changes.lock().unwrap_or_else(|e| e.into_inner());
        let v = self.version.fetch_add(1, Ordering::AcqRel) + 1;
        for &c in what {
            log.rows.push_back((v, c));
        }
        if what.is_empty() {
            log.rows.push_back((v, Change12::All));
        }
        while log.rows.len() > CHANGES {
            if let Some((old, _)) = log.rows.pop_front() {
                log.floor = log.floor.max(old);
            }
        }
    }

    /// Executor, at Execute12: whether an encode made at version `since` may resolve differently
    /// now. It may if a later change replaced or moved an object it reached (`keep`), placed a
    /// VA where it read the dummy (`unmapped`), or the log lost a row of a version after
    /// `since` (one bump can log more rows than the log keeps).
    pub(crate) fn changed_since(&self, since: u64, keep: &[Arc<Obj12<B>>], unmapped: bool) -> bool {
        if self.version() == since {
            return false;
        }
        let log = self.changes.lock().unwrap_or_else(|e| e.into_inner());
        if log.floor > since {
            return true;
        }
        let reached: HashSet<usize> = keep.iter().map(|o| Arc::as_ptr(o) as usize).collect();
        log.rows
            .iter()
            .filter(|(v, _)| *v > since)
            .any(|&(_, c)| match c {
                Change12::Obj(p) => reached.contains(&p),
                Change12::Grow => unmapped,
                Change12::All => true,
            })
    }

    /// Executor thread, once: the device's kernels. False if they were set already.
    pub(crate) fn set_kernels(&self, k: Kernels12<B>) -> bool {
        self.kernels.set(k).is_ok()
    }

    pub(crate) fn kernels(&self) -> Option<&Kernels12<B>> {
        self.kernels.get()
    }

    /// Executor thread: an object's Create record (replaces an entry with the same id).
    pub(crate) fn insert(&self, id: u32, obj: Obj12<B>) -> Arc<Obj12<B>> {
        let obj = Arc::new(obj);
        let old = self.shards[shard(id)]
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, obj.clone());
        if let Some(old) = old {
            self.bump(&[Change12::Obj(Arc::as_ptr(&old) as usize)]);
        }
        obj
    }

    /// The entry for `id`, if any.
    pub(crate) fn get(&self, id: u32) -> Option<Arc<Obj12<B>>> {
        self.shards[shard(id)]
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
    }

    /// `Va12{va, len, buffer, offset}`: places buffer `id` at `va`. False if `id` is not a
    /// buffer or the range is empty or wraps.
    pub(crate) fn map_va(&self, id: u32, va: u64, len: u64, offset: u64) -> bool {
        let Some(obj) = self.get(id) else {
            return false;
        };
        let Obj12::Buffer(b) = &*obj else {
            return false;
        };
        if offset.checked_add(len).is_none_or(|end| end > b.len) {
            return false;
        }
        let mut map = self.va.write().unwrap_or_else(|e| e.into_inner());
        let mut what: Vec<Change12> = va
            .checked_add(len)
            .map(|end| map.touched(id, va, end))
            .unwrap_or_default()
            .into_iter()
            .map(Change12::Obj)
            .collect();
        what.push(Change12::Grow);
        let ok = map.insert(id, va, len, obj, offset);
        drop(map);
        // after the write: a worker that read the old version is re-encoded
        self.bump(&what);
        ok
    }

    /// A `BufferMemory` switch (H4): buffer `id` now lives in `buf`; its VA placement and a
    /// pending destroy of this incarnation follow (an earlier incarnation's do not). False, and
    /// nothing changes, if `id` is not a buffer or `buf` is shorter than the current storage.
    pub(crate) fn switch_buffer(&self, id: u32, buf: Buf12<B>) -> bool {
        let Some(old) = self.get(id) else {
            return false;
        };
        let Obj12::Buffer(cur) = &*old else {
            return false;
        };
        if buf.len < cur.len {
            return false;
        }
        let obj = self.insert(id, Obj12::Buffer(buf));
        let mut graves = self.doomed.lock().unwrap_or_else(|e| e.into_inner());
        if graves.keys.remove(&key(id, &old)) {
            for d in graves
                .list
                .iter_mut()
                .filter(|d| d.1 == id && Arc::ptr_eq(&d.2, &old))
            {
                d.2 = obj.clone();
            }
            graves.keys.insert(key(id, &obj));
        }
        drop(graves);
        self.va
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retarget(id, &old, obj);
        // again after the VA moved (insert's own bump came before it)
        self.bump(&[Change12::Obj(Arc::as_ptr(&old) as usize)]);
        true
    }

    /// `Va12` with `len` 0: removes buffer `id`'s placement. False if it had none.
    pub(crate) fn unmap_va(&self, id: u32) -> bool {
        let Some(gone) = self
            .va
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)
        else {
            return false;
        };
        // the placement's own target: an earlier incarnation's when the id was re-created
        self.bump(&[Change12::Obj(Arc::as_ptr(&gone) as usize)]);
        true
    }

    /// Destroy at encode epoch `epoch`: the entry stays visible until [`Reg12::reap`] passes it.
    /// A second Destroy of the same entry keeps the first epoch.
    pub(crate) fn remove(&self, id: u32, epoch: u64) {
        let Some(obj) = self.get(id) else { return };
        let mut graves = self.doomed.lock().unwrap_or_else(|e| e.into_inner());
        if graves.keys.insert(key(id, &obj)) {
            graves.list.push((epoch, id, obj));
        }
    }

    /// Every encode job queued up to epoch `done` has finished: drops the entries destroyed up to
    /// it (and their VA placements). An id re-created since keeps its new entry. Returns how many
    /// were dropped.
    pub(crate) fn reap(&self, done: u64) -> usize {
        let due: Vec<(u32, Arc<Obj12<B>>)> = {
            let mut graves = self.doomed.lock().unwrap_or_else(|e| e.into_inner());
            let Graves { list, keys } = &mut *graves;
            let mut due = Vec::new();
            list.retain(|(epoch, id, obj)| {
                let keep = *epoch > done;
                if !keep {
                    keys.remove(&key(*id, obj));
                    due.push((*id, obj.clone()));
                }
                keep
            });
            due
        };
        let mut n = 0;
        for (id, obj) in due {
            let removed = {
                let mut map = self.shards[shard(id)]
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                let same = map.get(&id).is_some_and(|cur| Arc::ptr_eq(cur, &obj));
                same && map.remove(&id).is_some()
            };
            self.va
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove_target(id, &obj);
            n += usize::from(removed);
            self.bump(&[Change12::Obj(Arc::as_ptr(&obj) as usize)]);
        }
        n
    }

    /// The buffer entry and Metal address of a D3D12 GPU VA, or None if no live placement covers it.
    pub(crate) fn resolve_va(&self, va: u64) -> Option<(Arc<Obj12<B>>, u64)> {
        let map = self.va.read().unwrap_or_else(|e| e.into_inner());
        let (obj, off) = map.lookup(va)?;
        let Obj12::Buffer(b) = &**obj else {
            return None;
        };
        Some((obj.clone(), b.addr.wrapping_add(off)))
    }

    /// The zeroed buffer for unmapped VAs (L4).
    pub(crate) fn dummy(&self) -> &Arc<Obj12<B>> {
        &self.dummy
    }

    /// The dummy buffer's Metal address.
    pub(crate) fn dummy_addr(&self) -> u64 {
        match &*self.dummy {
            Obj12::Buffer(b) => b.addr,
            _ => 0,
        }
    }

    /// Every buffer entry and the dummy (the mock encoder's residency set).
    #[cfg(test)]
    pub(crate) fn buffers(&self) -> Vec<Arc<Obj12<B>>> {
        let mut v = vec![self.dummy.clone()];
        for s in &self.shards {
            let map = s.read().unwrap_or_else(|e| e.into_inner());
            v.extend(
                map.values()
                    .filter(|o| matches!(***o, Obj12::Buffer(_)))
                    .cloned(),
            );
        }
        v
    }

    /// Live VA placements.
    pub(crate) fn va_len(&self) -> usize {
        self.va.read().unwrap_or_else(|e| e.into_inner()).len()
    }
}
