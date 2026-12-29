//! Descriptor heaps (protocol 1.19 `DescriptorHeap`, `HeapWrite`, `HeapTables`; d3d12.md
//! 12.18-12.20): the D3D12 bindless path. Shaders translated with a slot map's *heap ranges*
//! (vmmate-dxil `HEAP_TABLE`) read 32-byte records of a heap through `VmmHeapArgs` at
//! `[[buffer(29)]]` instead of slots, so unbounded `Texture2D[]` arrays in register spaces
//! (Wicked Engine) need no slots.
//!
//! - **Records** (vmmate-dxil root.rs layout): bytes 0-7 a buffer view's GPU address
//!   (`va`, at the view's offset), 8-11 its size, 12-15 its stride (typed views: the DXGI
//!   format of a view on the address path, else 0; UAV textures: `REC_ATOMIC64_TEXTURE` for
//!   an RG32Uint view with ShaderAtomic usage, else 0; vmmate-dxil typed.rs), 16-23 a UAV's counter
//!   address (the D3D12 counter resource, else the heap's scratch word), 24-31 the
//!   `MTLResourceID` of the texture, texture buffer or typed buffer view; a sampler record
//!   holds its sampler's `MTLResourceID` at 0. A buffer view fills both halves, so the shader's
//!   declaration (raw / structured / typed) picks what it reads. Record `count` (one past the
//!   app's) is all zeros: the null record every out-of-range index clamps to.
//! - **Lifetime** (eng review 12.19 item 1): each record keeps strong references to what it
//!   names (texture, parent, buffer, counter, sampler), so a resource the app released while
//!   its descriptor stays in the heap is never freed under a shader. Overwritten records and
//!   destroyed heaps retire their references with the encoding serial (`graveyard`), dropped
//!   once that command buffer completed.
//! - **Buffers never move** (item 2): every buffer a record names is pinned (its updates are
//!   ordered blits, `Executor::update_buffer`), so the address stays valid.
//! - **Residency**: one `MTLResidencySet` per heap holds every allocation a record names and
//!   the record buffer (added on write, removed when the last record naming it goes,
//!   committed before the next draw / dispatch that reads the heap); attached to the queue,
//!   so no per-encoder `useResource` for read-only textures.
//! - **Hazards**: Metal does not track resources reached through addresses / resource IDs.
//!   Each encoder that reads a heap declares the heap's *hazard set* once with
//!   `useResources` (every buffer, and textures that can be render targets or UAVs: what the
//!   GPU may have written earlier), so Metal orders it after earlier writers and later
//!   tracked users after it. Static textures rely on residency only (their uploads complete
//!   in queue order before the heap is read, except a blit in the same command buffer).
//! - **Ordering** (item 4): HeapWrite is applied when the executor reaches it in the stream,
//!   writing shared memory the GPU reads at execution: D3D12 forbids rewriting a descriptor
//!   the GPU may still read, and the app only learns of completion through our fences.
//! - **Bounds** (item 6): heap ids, `first + n <= count`, object ids (unknown or of the wrong
//!   kind: null record), counts within the decoder's limits and a stream total
//!   ([`MAX_RECORDS`]); shaders clamp indices into `count`.

use crate::bind::{Buf, CounterPin};
use crate::compute::{Uav, UavTarget};
use crate::{ExecError, Executor, IdMap, Object};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use vmmate_gpucmd::cmd::{ShaderStage, heap_record};
use vmmate_gpucmd::hazard::{Mem, Named};
use vmmate_metal::{Buffer, Id, ResidencySet, Sampler, SamplerDesc, Texture, TextureUsage};

/// Argument-buffer samplers left free below the device's cap (see `ab_sampler`).
const SAMPLER_CAP_MARGIN: usize = 16;

/// Heap uids and hazard-set versions: one process-wide counter, so a heap recreated under a
/// reused id never matches a stale `(id, version)` an encoder recorded.
static GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_generation() -> u64 {
    GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// Bytes per record.
pub(crate) const RECORD: usize = vmmate_dxil::msl::HEAP_RECORD_BYTES;
/// Records of all descriptor heaps of one stream (32 bytes each: 128 MiB).
pub(crate) const MAX_RECORDS: u64 = 4_000_000;
/// Descriptor heaps of one stream.
pub(crate) const MAX_HEAPS: usize = 64;
/// `VmmHeapArgs` bytes.
pub(crate) const ARGS_BYTES: usize = vmmate_dxil::msl::HEAP_ARGS_BYTES;
const TABLES: usize = vmmate_dxil::msl::HEAP_TABLES as usize;

/// What one record keeps alive.
#[derive(Default)]
struct Keep {
    tex: Option<Arc<Texture>>,
    parent: Option<Arc<Texture>>,
    buf: Option<Arc<Buf>>,
    ctr: Option<Arc<CounterPin>>,
    #[allow(dead_code, reason = "held to keep the sampler alive")]
    smp: Option<Arc<Sampler>>,
    /// The record names a UAV (its buffers are GPU-written through the heap).
    uav: bool,
}

/// An allocation the heap's residency set holds, with the records naming it.
struct Alloc {
    n: u32,
    tex: Option<Arc<Texture>>,
    buf: Option<Buffer>,
    hazard: bool,
    /// Its memory in [`DescHeap::named`].
    mem: Mem<usize>,
}

pub(crate) struct DescHeap {
    pub samplers: bool,
    pub count: u32,
    /// `(count + 1)` records, then the 16-byte counter scratch.
    pub records: Buffer,
    keeps: Vec<Option<Box<Keep>>>,
    /// Shared with the native-list MTL4 queue (`d12n::glue`), which holds it until its reap.
    set: Option<Arc<ResidencySet>>,
    set_dirty: bool,
    allocs: HashMap<usize, Alloc>,
    /// Raw ids of the hazard set, rebuilt when `hazards_dirty`.
    hazards: Vec<Id>,
    hazards_dirty: bool,
    /// Buffers UAV records name (GPU-written through the heap), by record count.
    uav_bufs: HashMap<usize, (u32, Arc<Buf>)>,
    /// A fresh generation whenever the hazard set changes (encoders re-declare it); unique
    /// across heaps and their recreations.
    pub version: u64,
    /// This heap's identity (a generation taken at creation): graveyard entries naming a
    /// heap id only apply to the heap they came from.
    uid: u64,
    /// The memory of every allocation in `allocs` (ER2, `hazard`): what the heap's live
    /// records name, and the overwritten ones until their command buffers complete.
    named: Named<usize>,
}

// SAFETY: the raw ids in `hazards` are only dereferenced by Metal calls on the executor
// thread; every one of them is kept alive by `allocs` while it is listed.
unsafe impl Send for DescHeap {}

impl DescHeap {
    fn counter_scratch_offset(&self) -> usize {
        (self.count as usize + 1) * RECORD
    }

    /// This heap's identity (unique across heaps and their recreations).
    pub fn uid(&self) -> u64 {
        self.uid
    }

    /// GPU address of the records.
    pub fn address(&self) -> u64 {
        self.records.gpu_address()
    }

    /// The heap's residency set (None: Metal made none).
    pub(crate) fn residency(&self) -> Option<&Arc<ResidencySet>> {
        self.set.as_ref()
    }

    fn alloc_add(&mut self, key: usize, tex: Option<&Arc<Texture>>, buf: Option<&Buffer>) {
        let hazard = buf.is_some()
            || tex.is_some_and(|t| {
                let u = t.usage();
                u.contains(TextureUsage::RENDER_TARGET) || u.contains(TextureUsage::SHADER_WRITE)
            })
            || self.set.is_none();
        let e = self.allocs.entry(key).or_insert_with(|| {
            if let Some(s) = &self.set {
                if let Some(t) = tex {
                    s.add_texture(t);
                }
                if let Some(b) = buf {
                    s.add_buffer(b);
                }
                self.set_dirty = true;
            }
            if hazard {
                self.hazards_dirty = true;
            }
            // a UAV with a counter indexes its texture only: the uploads that may hoist are
            // texture uploads (`hazard::Executor::upload_hoistable`)
            let mem = match (tex, buf) {
                (Some(t), _) => crate::hazard::mem(t),
                (None, Some(b)) => Mem::Own(b.raw() as usize),
                (None, None) => Mem::Own(0),
            };
            self.named.add(mem);
            Alloc {
                n: 0,
                tex: tex.cloned(),
                buf: buf.cloned(),
                hazard,
                mem,
            }
        });
        e.n += 1;
    }

    fn alloc_drop(&mut self, key: usize) {
        let Some(e) = self.allocs.get_mut(&key) else {
            return;
        };
        e.n -= 1;
        if e.n > 0 {
            return;
        }
        let Some(e) = self.allocs.remove(&key) else {
            return;
        };
        if let Some(s) = &self.set {
            if let Some(t) = &e.tex {
                s.remove_texture(t);
            }
            if let Some(b) = &e.buf {
                s.remove_buffer(b);
            }
            self.set_dirty = true;
        }
        if e.hazard {
            self.hazards_dirty = true;
        }
        self.named.remove(e.mem);
    }

    /// The allocations a record's references name: (key, texture, buffer).
    fn allocations(k: &Keep) -> Vec<(usize, Option<Arc<Texture>>, Option<Buffer>)> {
        let mut v = Vec::new();
        let tex = |t: &Arc<Texture>| match t.buffer_source() {
            Some((b, _, _)) => (b.raw() as usize, None, Some(b.clone())),
            None => (t.raw() as usize, Some(t.clone()), None),
        };
        // a texture view's allocation is its parent's
        if let Some(t) = k.parent.as_ref().or(k.tex.as_ref()) {
            v.push(tex(t));
        }
        if let Some(b) = &k.buf {
            v.push((b.buffer.raw() as usize, None, Some(b.buffer.clone())));
        }
        if let Some(c) = &k.ctr {
            v.push((
                c.buf.buffer.raw() as usize,
                None,
                Some(c.buf.buffer.clone()),
            ));
        }
        v.dedup_by_key(|a| a.0);
        v
    }

    fn track(&mut self, k: &Keep) {
        for (key, t, b) in Self::allocations(k) {
            self.alloc_add(key, t.as_ref(), b.as_ref());
        }
        if k.uav
            && let Some(b) = &k.buf
        {
            let e = self
                .uav_bufs
                .entry(Arc::as_ptr(b) as usize)
                .or_insert_with(|| (0, b.clone()));
            e.0 += 1;
        }
    }

    fn untrack(&mut self, k: &Keep) {
        for (key, _, _) in Self::allocations(k) {
            self.alloc_drop(key);
        }
        if k.uav
            && let Some(b) = &k.buf
        {
            let key = Arc::as_ptr(b) as usize;
            if let Some(e) = self.uav_bufs.get_mut(&key) {
                e.0 -= 1;
                if e.0 == 0 {
                    self.uav_bufs.remove(&key);
                }
            }
        }
    }

    /// Replaces record `i` (bytes and references); returns the references it held. They stay
    /// tracked (resident, in the hazard set) until the caller's graveyard entry retires them
    /// once the command buffers that may read them completed ([`Heaps::collect`]).
    fn put(&mut self, i: usize, bytes: &[u8; RECORD], keep: Option<Keep>) -> Option<Box<Keep>> {
        // (in range: the caller checked first + n <= count)
        let _ = self.records.write(i * RECORD, bytes);
        if let Some(k) = &keep {
            self.track(k);
        }
        if self.keeps.len() <= i && keep.is_some() {
            self.keeps.resize_with(i + 1, || None);
        }
        match self.keeps.get_mut(i) {
            Some(slot) => std::mem::replace(slot, keep.map(Box::new)),
            None => None,
        }
    }

    /// The hazard set (raw MTLResource ids), rebuilt if it changed.
    pub fn hazards(&mut self) -> &[Id] {
        if self.hazards_dirty {
            self.hazards.clear();
            for a in self.allocs.values().filter(|a| a.hazard) {
                if let Some(t) = &a.tex {
                    self.hazards.push(t.raw());
                }
                if let Some(b) = &a.buf {
                    self.hazards.push(b.raw());
                }
            }
            self.hazards.push(self.records.raw());
            self.hazards_dirty = false;
            self.version = next_generation();
        }
        &self.hazards
    }

    /// Publishes residency changes (before encoding work that reads the heap).
    pub fn commit(&mut self) {
        if self.set_dirty
            && let Some(s) = &self.set
        {
            s.commit();
        }
        self.set_dirty = false;
    }

    /// Records the GPU may write through this heap's UAV records in command buffer `serial`.
    pub fn uav_writes(&self, serial: u64) {
        for (_, b) in self.uav_bufs.values() {
            b.gpu_writes(serial);
        }
    }

    /// Points records naming texture `from` at `to` (a texture recreated with
    /// pixel-format-view usage, or a view of it remade).
    /// Returns the replaced records' old references: in-flight command buffers may still read
    /// `from` through them, so they go to the graveyard, still tracked.
    #[allow(
        clippy::vec_box,
        reason = "the boxes move into the graveyard as they are"
    )]
    fn replace_texture(&mut self, from: &Arc<Texture>, to: &Arc<Texture>) -> Vec<Box<Keep>> {
        let mut olds = Vec::new();
        for i in 0..self.keeps.len() {
            let hit = self.keeps[i].as_ref().is_some_and(|k| {
                k.tex.as_ref().is_some_and(|t| Arc::ptr_eq(t, from))
                    || k.parent.as_ref().is_some_and(|t| Arc::ptr_eq(t, from))
            });
            if !hit {
                continue;
            }
            let Some(old) = self.keeps[i].take() else {
                continue;
            };
            let mut k = Keep {
                tex: old.tex.clone(),
                parent: old.parent.clone(),
                buf: old.buf.clone(),
                ctr: old.ctr.clone(),
                smp: old.smp.clone(),
                uav: old.uav,
            };
            for t in [&mut k.tex, &mut k.parent].into_iter().flatten() {
                if Arc::ptr_eq(t, from) {
                    *t = to.clone();
                }
            }
            // `to` resident before the record names it (command buffers already committed
            // may read the record), `from` stays resident until `old` retires
            self.track(&k);
            if let Some(s) = &self.set
                && self.set_dirty
            {
                s.commit();
                self.set_dirty = false;
            }
            if let Some(t) = &k.tex {
                let _ = self
                    .records
                    .write(i * RECORD + 24, &t.gpu_resource_id().to_le_bytes());
            }
            self.keeps[i] = Some(Box::new(k));
            olds.push(old);
        }
        olds
    }
}

/// One stage's heap tables (`Ext::HeapTables`).
#[derive(Clone, Copy)]
pub(crate) struct StageHeaps {
    pub res: u32,
    pub smp: u32,
    pub bases: [u32; TABLES],
}

impl Default for StageHeaps {
    fn default() -> Self {
        StageHeaps {
            res: 0,
            smp: 0,
            bases: [0; TABLES],
        }
    }
}

/// The executor's descriptor heaps.
#[derive(Default)]
pub(crate) struct Heaps {
    pub map: IdMap<DescHeap>,
    /// Records of all live heaps (against [`MAX_RECORDS`]).
    records: u64,
    /// Per stage (vertex, pixel, geometry, compute, hull, domain: [`stage_index`]).
    pub stages: [StageHeaps; 6],
    /// Overwritten records' references and destroyed heaps, with the serial of the command
    /// buffer that may still read them.
    graveyard: Vec<(u64, Grave)>,
    /// Samplers built for argument buffers (shared by equal descriptions: Metal caps them).
    ab_samplers: Vec<(SamplerDesc, Arc<Sampler>)>,
    /// `ab_samplers`' index by description (CopyDescriptors of a whole sampler heap looks up
    /// every record).
    ab_index: HashMap<[u32; 12], usize>,
    /// Heaps whose hazard set the open render / compute encoder declared: (id, version,
    /// declared with write usage).
    pub used_render: Vec<(u32, u64, bool)>,
    pub used_compute: Vec<(u32, u64, bool)>,
    /// Records of destroyed heaps still in the graveyard (in the budget until dropped).
    grave_records: u64,
    /// The encoders (`Bindings::encoders`, `ComputeState::encoders`) the lists are for.
    render_epoch: u64,
    compute_epoch: u64,
}

enum Grave {
    /// A record's old references: still tracked by heap `id` (uid `uid`) until dropped.
    Keep {
        id: u32,
        uid: u64,
        keep: Box<Keep>,
    },
    Heap(Box<DescHeap>),
}

/// [`Heaps::stages`] indices of the tessellation stages (protocol 1.20).
pub(crate) const HULL_HEAPS: usize = 4;
pub(crate) const DOMAIN_HEAPS: usize = 5;

pub(crate) fn stage_index(s: ShaderStage) -> Option<usize> {
    match s {
        ShaderStage::Vertex => Some(0),
        ShaderStage::Pixel => Some(1),
        ShaderStage::Geometry => Some(2),
        ShaderStage::Compute => Some(3),
        ShaderStage::Hull => Some(HULL_HEAPS),
        ShaderStage::Domain => Some(DOMAIN_HEAPS),
        // (never named by a binding command: mesh pipelines' heap ranges are refused, `mesh12`)
        ShaderStage::Amplification | ShaderStage::Mesh => None,
    }
}

impl Heaps {
    /// Drops what no command buffer can read any more.
    /// `lane`: the async compute lane's queue (`lanes`), which carries the same residency sets.
    pub fn collect(
        &mut self,
        completed: u64,
        queue: &vmmate_metal::Queue,
        lane: Option<&vmmate_metal::Queue>,
    ) {
        if self.graveyard.iter().all(|(s, _)| *s > completed) {
            return;
        }
        let mut touched: Vec<u32> = Vec::new();
        for (s, g) in std::mem::take(&mut self.graveyard) {
            if s > completed {
                self.graveyard.push((s, g));
                continue;
            }
            match g {
                // residency and hazards drop the old references only now
                Grave::Keep { id, uid, keep } => {
                    if let Some(h) = self.map.get_mut(&id).filter(|h| h.uid == uid) {
                        h.untrack(&keep);
                        if !touched.contains(&id) {
                            touched.push(id);
                        }
                    }
                }
                Grave::Heap(h) => {
                    if let Some(set) = &h.set {
                        queue.remove_residency_set(set);
                        if let Some(q) = lane {
                            q.remove_residency_set(set);
                        }
                    }
                    self.grave_records -= u64::from(h.count);
                }
            }
        }
        // removals take effect for the next work; nothing in flight reads them any more
        for id in touched {
            if let Some(h) = self.map.get_mut(&id) {
                h.commit();
            }
        }
    }

    /// Records of live heaps and of destroyed heaps not yet dropped.
    pub fn budget_used(&self) -> u64 {
        self.records + self.grave_records
    }

    /// Whether destroyed heaps still wait in the graveyard.
    pub fn graves_hold_heaps(&self) -> bool {
        self.grave_records > 0
    }

    /// Whether any graphics stage (VS, PS, GS, HS, DS) has a resource descriptor heap bound.
    pub fn any_graphics_bound(&self) -> bool {
        [0, 1, 2, HULL_HEAPS, DOMAIN_HEAPS]
            .iter()
            .any(|&si| self.stages[si].res != 0)
    }

    /// Whether the compute stage has a resource descriptor heap bound.
    pub fn any_compute_bound(&self) -> bool {
        self.stages[3].res != 0
    }

    /// `VmmHeapArgs` for stage `si` (missing heaps: the dummy buffer, count 0, so every
    /// index reads its zeros; the bool says the dummy is read and must be declared).
    pub fn args(&self, si: usize, dummy: &Buffer) -> ([u8; ARGS_BYTES], bool) {
        let st = &self.stages[si];
        let mut a = [0u8; ARGS_BYTES];
        let (res, res_n) = match self.map.get(&st.res).filter(|h| !h.samplers) {
            Some(h) => (h.address(), h.count),
            None => (dummy.gpu_address(), 0),
        };
        let (smp, smp_n) = match self.map.get(&st.smp).filter(|h| h.samplers) {
            Some(h) => (h.address(), h.count),
            None => (dummy.gpu_address(), 0),
        };
        a[0..8].copy_from_slice(&res.to_le_bytes());
        a[8..16].copy_from_slice(&smp.to_le_bytes());
        a[16..20].copy_from_slice(&res_n.to_le_bytes());
        a[20..24].copy_from_slice(&smp_n.to_le_bytes());
        for (k, b) in st.bases.iter().enumerate() {
            a[24 + 4 * k..28 + 4 * k].copy_from_slice(&b.to_le_bytes());
        }
        (a, res_n == 0 || smp_n == 0)
    }

    /// Before a draw / dispatch whose shaders read heap ranges: residency committed, the
    /// heaps' hazard sets declared on the encoder once (per encoder and heap version), the
    /// heaps' UAV buffers marked written. Returns the raw ids to declare (empty: none new)
    /// and whether any is written by the shaders.
    pub(crate) fn for_encoder(
        &mut self,
        stages: &[usize],
        (compute, encoder): (bool, u64),
        writes: bool,
        serial: u64,
        declared: &mut u64,
    ) -> Vec<Id> {
        let (used, epoch) = if compute {
            (&mut self.used_compute, &mut self.compute_epoch)
        } else {
            (&mut self.used_render, &mut self.render_epoch)
        };
        if *epoch != encoder {
            used.clear();
            *epoch = encoder;
        }
        let mut ids = Vec::new();
        let mut want: Vec<u32> = Vec::new();
        for &si in stages {
            for id in self.stage_heaps(si) {
                if !want.contains(&id) {
                    want.push(id);
                }
            }
        }
        for id in want {
            let Some(h) = self.map.get_mut(&id) else {
                continue;
            };
            h.commit();
            if writes {
                h.uav_writes(serial);
            }
            let hz = h.hazards().to_vec();
            let v = h.version;
            let used = if compute {
                &mut self.used_compute
            } else {
                &mut self.used_render
            };
            // a write declaration covers reads; a read one does not cover a later writer:
            // useResources(..., Write) is declared again
            if used
                .iter()
                .any(|&(u, uv, w)| u == id && uv == v && (w || !writes))
            {
                continue;
            }
            used.retain(|(u, _, _)| *u != id);
            used.push((id, v, writes));
            ids.extend(hz);
            *declared += 1;
        }
        ids
    }

    /// Whether heap `id` (the instance with `uid`) may name memory sharing a byte with `m`
    /// (ER2): an unknown or recreated heap may name anything.
    pub fn names(&self, id: u32, uid: u64, m: &Mem<usize>) -> bool {
        self.map
            .get(&id)
            .filter(|h| h.uid == uid)
            .is_none_or(|h| h.named.names(m))
    }

    /// The heaps stage `si` reads (ids of live heaps).
    pub fn stage_heaps(&self, si: usize) -> impl Iterator<Item = u32> + '_ {
        let st = &self.stages[si];
        [st.res, st.smp]
            .into_iter()
            .filter(|id| *id != 0 && self.map.contains_key(id))
    }
}

/// Little-endian record bytes.
fn record(va: u64, size: u32, stride: u32, ctr: u64, id: u64) -> [u8; RECORD] {
    let mut r = [0u8; RECORD];
    r[0..8].copy_from_slice(&va.to_le_bytes());
    r[8..12].copy_from_slice(&size.to_le_bytes());
    r[12..16].copy_from_slice(&stride.to_le_bytes());
    r[16..24].copy_from_slice(&ctr.to_le_bytes());
    r[24..32].copy_from_slice(&id.to_le_bytes());
    r
}

fn clamp_u32(v: u64) -> u32 {
    u32::try_from(v).unwrap_or(u32::MAX)
}

impl Executor {
    /// `Ext::DescriptorHeap`: creates heap `id` of `count` null records, or destroys it
    /// (`count` 0).
    pub(crate) fn descriptor_heap(
        &mut self,
        op: u16,
        id: u32,
        count: u32,
        samplers: bool,
    ) -> Result<(), ExecError> {
        let bad = |what| ExecError::BadValue { op, what };
        if id == 0 {
            return Err(bad("descriptor heap id 0"));
        }
        if count == 0 {
            let h = self
                .heaps
                .map
                .remove(&id)
                .ok_or(ExecError::UnknownId { op, id })?;
            self.n12_destroy(id);
            self.heaps.records -= u64::from(h.count);
            // its records stay in the budget until the graveyard drops it
            self.heaps.grave_records += u64::from(h.count);
            // (its residency set leaves the queue once the GPU is done with it: `collect`)
            let serial = self.encoding_serial();
            self.heaps
                .graveyard
                .push((serial, Grave::Heap(Box::new(h))));
            return Ok(());
        }
        if self.heaps.map.contains_key(&id) {
            return Err(ExecError::DuplicateId { op, id });
        }
        if self.heaps.map.len() >= MAX_HEAPS {
            return Err(bad("too many descriptor heaps"));
        }
        if self.heaps.budget_used() + u64::from(count) > MAX_RECORDS
            && self.heaps.graves_hold_heaps()
        {
            // destroyed heaps still held for the GPU: wait for it, then drop them
            self.sync(op, crate::SyncCause::Heap)?;
            let lane = self.lanes.as_deref().map(crate::lanes::Lanes::parked_queue);
            self.heaps.collect(self.release_serial(), &self.queue, lane);
        }
        if self.heaps.budget_used() + u64::from(count) > MAX_RECORDS {
            return Err(bad("descriptor heap records past the stream's budget"));
        }
        let metal = |msg| ExecError::Metal { op, msg };
        let len = (count as usize + 1) * RECORD + 16;
        // zero-filled: every record starts null
        let records = self.device.new_buffer(len).map_err(metal)?;
        let set = self.device.new_residency_set(64).ok().map(Arc::new);
        if let Some(s) = &set {
            s.add_buffer(&records);
            s.commit();
            self.queue.add_residency_set(s);
            if let Some(l) = self.lanes.as_deref() {
                l.parked_queue().add_residency_set(s);
            }
        }
        self.heaps.records += u64::from(count);
        self.heaps.map.insert(
            id,
            DescHeap {
                samplers,
                count,
                records,
                keeps: Vec::new(),
                set,
                set_dirty: false,
                allocs: HashMap::new(),
                hazards: Vec::new(),
                hazards_dirty: true,
                uav_bufs: HashMap::new(),
                version: next_generation(),
                uid: next_generation(),
                named: Named::default(),
            },
        );
        self.n12_heap(id);
        Ok(())
    }

    /// `Ext::HeapWrite`: records `first..` of heap `heap` (`entries`: four words each).
    pub(crate) fn heap_write(
        &mut self,
        op: u16,
        heap: u32,
        first: u32,
        entries: &[u32],
    ) -> Result<(), ExecError> {
        let n = entries.len() / heap_record::WORDS;
        let (count, samplers, scratch) = match self.heaps.map.get(&heap) {
            Some(h) => (
                h.count,
                h.samplers,
                h.address() + h.counter_scratch_offset() as u64,
            ),
            None => return Err(ExecError::UnknownId { op, id: heap }),
        };
        if u64::from(first) + n as u64 > u64::from(count) {
            return Err(ExecError::BadValue {
                op,
                what: "heap write past the heap",
            });
        }
        let serial = self.encoding_serial();
        let mut nulls = 0u64;
        for (k, w) in entries
            .as_chunks::<{ heap_record::WORDS }>()
            .0
            .iter()
            .enumerate()
        {
            let (bytes, keep) = match self.heap_record(w, samplers, scratch) {
                Some((b, k)) => (b, Some(k)),
                None => {
                    nulls += u64::from(w[0] != heap_record::NULL);
                    ([0u8; RECORD], None)
                }
            };
            let Some(h) = self.heaps.map.get_mut(&heap) else {
                break;
            };
            let uid = h.uid;
            if let Some(old) = h.put(first as usize + k, &bytes, keep) {
                self.heaps.graveyard.push((
                    serial,
                    Grave::Keep {
                        id: heap,
                        uid,
                        keep: old,
                    },
                ));
            }
        }
        self.stats.heap_records += n as u64;
        self.stats.heap_null_records += nulls;
        Ok(())
    }

    /// One record's bytes and references; None: a null record (NULL, an unknown object, or
    /// one of the wrong kind for the record or the heap).
    fn heap_record(
        &mut self,
        w: &[u32],
        samplers: bool,
        scratch: u64,
    ) -> Option<([u8; RECORD], Keep)> {
        let (kind, id, offset, size) = (w[0], w[1], w[2], w[3]);
        if (kind == heap_record::SAMPLER) != samplers || kind == heap_record::NULL {
            return None;
        }
        match (kind, self.objects.get(&id)?) {
            (heap_record::SRV, Object::View(v))
                if v.kind == vmmate_gpucmd::cmd::ViewKind::ShaderResource =>
            {
                let t = v.texture.clone();
                let parent = (!Arc::ptr_eq(&v.parent, &v.texture)).then(|| v.parent.clone());
                let id = t.gpu_resource_id();
                if let Some(a) = &v.addr {
                    // the address path: the view's bytes and DXGI format (bytes 12-15)
                    a.buf.pin();
                    return Some((
                        record(
                            a.buf.buffer.gpu_address() + a.offset,
                            clamp_u32(a.len),
                            a.format,
                            0,
                            id,
                        ),
                        Keep {
                            tex: Some(t),
                            buf: Some(a.buf.clone()),
                            ..Keep::default()
                        },
                    ));
                }
                let r = match t.buffer_source() {
                    Some((b, off, len)) => record(
                        b.gpu_address() + off as u64,
                        clamp_u32(len as u64),
                        0,
                        0,
                        id,
                    ),
                    None => record(0, 0, 0, 0, id),
                };
                Some((
                    r,
                    Keep {
                        tex: Some(t),
                        parent,
                        ..Keep::default()
                    },
                ))
            }
            (heap_record::UAV, Object::Uav(u)) => Some(uav_record(u, scratch)),
            (heap_record::CBV, Object::Buffer(b)) => {
                let off = u64::from(offset);
                if off >= b.len || size == 0 {
                    return None;
                }
                let len = u64::from(size).min(b.len - off);
                b.pin();
                Some((
                    record(b.buffer.gpu_address() + off, clamp_u32(len), 0, 0, 0),
                    Keep {
                        buf: Some(b.clone()),
                        ..Keep::default()
                    },
                ))
            }
            (heap_record::SAMPLER, Object::Sampler(_, d, _)) => {
                let d = *d;
                let s = self.ab_sampler(&d)?;
                let mut r = [0u8; RECORD];
                r[0..8].copy_from_slice(&s.gpu_resource_id().to_le_bytes());
                Some((
                    r,
                    Keep {
                        smp: Some(s),
                        ..Keep::default()
                    },
                ))
            }
            _ => None,
        }
    }

    /// The argument-buffer sampler for `d` (built once per distinct description).
    fn ab_sampler(&mut self, d: &SamplerDesc) -> Option<Arc<Sampler>> {
        let key = d.key();
        if let Some(&i) = self.heaps.ab_index.get(&key) {
            return self.heaps.ab_samplers.get(i).map(|(_, s)| s.clone());
        }
        // Past the device's cap (kept below it: other executors of the device count too) the
        // closest sampler serves: a slightly wrong sampler, not a null record the shader
        // faults on.
        if crate::cbbudget::progress_on()
            && self.heaps.ab_samplers.len() + SAMPLER_CAP_MARGIN
                >= self.device.max_argument_buffer_samplers()
            && let Some((i, (_, s))) = self
                .heaps
                .ab_samplers
                .iter()
                .enumerate()
                .min_by_key(|(_, (x, _))| d.distance(x))
        {
            let s = s.clone();
            self.heaps.ab_index.insert(key, i); // the search once per description
            static LOGGED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!(
                    "vmmate-gpu: more distinct heap samplers than the device allows: reusing the closest"
                );
            }
            return Some(s);
        }
        let s = Arc::new(self.device.new_sampler_for_argument_buffers(d).ok()?);
        self.heaps
            .ab_index
            .insert(key, self.heaps.ab_samplers.len());
        self.heaps.ab_samplers.push((*d, s.clone()));
        Some(s)
    }

    /// `Ext::HeapTables`.
    pub(crate) fn heap_tables(
        &mut self,
        op: u16,
        stage: ShaderStage,
        res: u32,
        smp: u32,
        bases: &[u32],
    ) -> Result<(), ExecError> {
        let si = stage_index(stage).ok_or(ExecError::BadValue {
            op,
            what: "heap table stage",
        })?;
        let mut b = [0u32; TABLES];
        for (d, s) in b.iter_mut().zip(bases) {
            *d = *s;
        }
        self.heaps.stages[si] = StageHeaps { res, smp, bases: b };
        Ok(())
    }

    /// Points heap records at a recreated texture (`upgrade_texture`).
    /// The old references retire with the encoding serial: command buffers
    /// already committed may read `from` through the records.
    pub(crate) fn heaps_replace_texture(&mut self, from: &Arc<Texture>, to: &Arc<Texture>) {
        let serial = self.encoding_serial();
        for (&id, h) in self.heaps.map.iter_mut() {
            let uid = h.uid;
            for keep in h.replace_texture(from, to) {
                self.heaps
                    .graveyard
                    .push((serial, Grave::Keep { id, uid, keep }));
            }
        }
    }
}

/// A UAV's record: buffer views fill the address half (counter: the counter resource or the
/// heap's scratch word) and the typed view's resource ID; texture views the resource ID.
fn uav_record(u: &Uav, scratch: u64) -> ([u8; RECORD], Keep) {
    let ctr = u.ext_counter.clone();
    let ctr_va = ctr
        .as_ref()
        .map_or(scratch, |c| c.buf.buffer.gpu_address() + c.offset);
    match &u.target {
        UavTarget::Buffer {
            buf,
            offset,
            size,
            typed,
            addr_fmt,
        } => {
            buf.pin();
            let id = typed.as_ref().map_or(0, |t| t.gpu_resource_id());
            // bytes 12-15: a typed view's address-path format (0: its texture buffer; never
            // the buffer's stride, which a typed shader would take for a format), else the
            // stride (read by no shader)
            let word = if typed.is_some() {
                *addr_fmt
            } else {
                buf.stride
            };
            (
                record(
                    buf.buffer.gpu_address() + offset,
                    clamp_u32(*size),
                    word,
                    ctr_va,
                    id,
                ),
                Keep {
                    tex: typed.clone(),
                    buf: Some(buf.clone()),
                    ctr,
                    uav: true,
                    ..Keep::default()
                },
            )
        }
        UavTarget::Texture(v) => {
            let parent = (!Arc::ptr_eq(&v.parent, &v.texture)).then(|| v.parent.clone());
            // bytes 12-15: the tag a heap-indexed 64-bit texture atomic checks (an RG32Uint
            // view of a texture with ShaderAtomic usage; review b3b MED-3)
            let word = if v.texture.format() == vmmate_metal::PixelFormat::Rg32Uint
                && v.parent
                    .usage()
                    .contains(vmmate_metal::TextureUsage::SHADER_ATOMIC)
            {
                vmmate_dxil::msl::REC_ATOMIC64_TEXTURE
            } else {
                0
            };
            (
                record(0, 0, word, ctr_va, v.texture.gpu_resource_id()),
                Keep {
                    tex: Some(v.texture.clone()),
                    parent,
                    ctr,
                    uav: true,
                    ..Keep::default()
                },
            )
        }
    }
}
