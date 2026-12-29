//! Reserved (D3D12 tiled) textures on Metal 4 placement sparse textures (protocol
//! [`vmmate_gpucmd::tiles::MINOR`], docs/designs/d3d12-tiled.md §4.2), behind
//! `VMMATE_D3D12_TILED=1` and a run-time probe of the device.
//!
//! - `Ext::TilePool`: a placement heap whose tiles sparse textures map (the D3D12 heap's own
//!   `CreateHeap` heap when it has memory: those are made sparse-compatible while this is on).
//! - `Ext::ReserveTexture` then `CreateTexture2D`: a placement sparse texture with every view
//!   usage up front (`upgrade_texture` would make a dense copy). Levels from D3D12's packed
//!   mip on (and Metal's own tail) are backed by a heap of the texture's own, mapped at creation.
//!   When Metal's tile shape does not tile D3D12's, or Metal's tail starts before D3D12's
//!   packed mips, the texture gets full storage and its mappings are ignored (tier 1: reading
//!   unmapped tiles is undefined, so full storage is a valid answer).
//! - `Ext::TileMappings`: the batch is committed (serial `S`); the tile worker waits on the CPU
//!   (bounded) for `S`, maps on the `MTL4CommandQueue` and signals the tile event with the next
//!   value; every executor buffer made after waits for it ([`Gate`], called from
//!   `LayerCopies`' waits: main buffers and the upload prologue). Every wait is on the CPU and
//!   bounded.

use crate::present::GATE_TIMEOUT_S;
use crate::{ExecError, Executor, Object, bind};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use vmmate_gpucmd::cmd::TileRun;
use vmmate_gpucmd::tiles::{Fit, Mapped, Page};
use vmmate_metal::{
    CommandBuffer, Device, Heap, PixelFormat, ResidencySet, SharedEvent, SparsePage, Texture,
    TextureDesc, TextureType, TextureUsage, TileMap,
};

/// `VMMATE_D3D12_TILED=1` and a device that runs placement sparse textures: probed once per
/// process (`supportsPlacementSparse`, an `MTL4CommandQueue`, and Metal's 64 KiB tile of
/// RGBA8 being D3D12's 128 x 128).
pub(crate) fn supported(device: &Device) -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        crate::allon::on_value(vmmate_brand::var("VMMATE_D3D12_TILED").ok().as_deref())
            && device.supports_placement_sparse()
            && device.sparse_tile_size(TextureType::D2, PixelFormat::Rgba8Unorm, 1, SparsePage::K64)
                == (128, 128, 1)
    })
}

fn once(flag: &AtomicBool, msg: &str) {
    if !flag.swap(true, Ordering::Relaxed) {
        eprintln!("vmmate-gpu: reserved textures: {msg}");
    }
}

/// Tile memory (`Ext::TilePool`): a sparse-compatible placement heap of `tiles` 64 KiB tiles.
pub(crate) struct Pool {
    heap: Heap,
    tiles: u64,
    /// Bytes charged to the stream's heap budget (0: the heap is a `CreateHeap` heap's).
    charged: Option<(Arc<bind::HeapBudget>, u64)>,
    set: Option<Set>,
}

/// The residency set of tile memory: pools are added on the executor thread and dropped on
/// the executor, the reaper or the tile thread.
type Set = Arc<Mutex<ResidencySet>>;

impl Drop for Pool {
    fn drop(&mut self) {
        if let Some(s) = self.set.as_ref().and_then(|s| s.lock().ok()) {
            s.remove_heap(&self.heap);
            s.commit();
        }
        if let Some((b, bytes)) = &self.charged {
            b.release(*bytes);
        }
    }
}

/// A reserved texture's tiling as the executor maps it.
struct Reserved {
    /// D3D12's tile (texels) and Metal's fit to it; None: full storage, mappings ignored.
    tile: (u32, u32),
    fit: Option<Fit>,
    size: (u32, u32),
    slices: u32,
    /// D3D12's first packed mip (the mip count: none).
    packed_mip: u32,
    /// The packed levels' memory (kept with the texture) and their mappings until made.
    tail: Option<Arc<Pool>>,
    tail_maps: Vec<TileMap>,
    /// The pools its tiles are mapped to, kept while some tile maps them (a D3D12 heap released
    /// with tiles still mapped must not free memory the texture reads), and which pool backs
    /// each standard tile.
    pools: HashMap<u32, Arc<Pool>>,
    mapped: Option<Mapped>,
}

/// The tile event executor buffers wait on (in `LayerCopies`' waits, so every buffer the
/// executor makes takes it).
#[derive(Default)]
pub(crate) struct Gate {
    event: Option<SharedEvent>,
    /// Mappings submitted / waited for by an executor command buffer, per queue (async compute
    /// lanes).
    last: u64,
    waited: [u64; vmmate_gpucmd::asyncq::LANES],
}

impl Gate {
    /// The tile event and the mappings submitted so far (what an MTL4 group waits for).
    pub(crate) fn last(&self) -> Option<(&SharedEvent, u64)> {
        self.event.as_ref().map(|e| (e, self.last))
    }

    /// Makes `cb` (a new executor buffer of queue `lane`) wait for the mappings submitted so
    /// far.
    pub(crate) fn wait_in(&mut self, cb: &mut CommandBuffer, lane: usize) {
        let l = lane.min(self.waited.len() - 1);
        if self.last > self.waited[l]
            && let Some(e) = &self.event
        {
            let _ = cb.encode_wait_timeout(e, self.last, GATE_TIMEOUT_S);
            self.waited[l] = self.last;
        }
    }

    /// Makes `cb` wait for every mapping not yet done (a buffer committed before one that
    /// waited: the upload prologue).
    pub(crate) fn wait_pending_in(&mut self, cb: &mut CommandBuffer) {
        if let Some(e) = &self.event
            && e.signaled_value() < self.last
        {
            let _ = cb.encode_wait_timeout(e, self.last, GATE_TIMEOUT_S);
            self.waited[0] = self.last;
        }
    }
}

/// One mapping update for the worker.
struct Job {
    after: u64,
    /// The batch's earlier buffers (prologues, jobs) still tracked: the event alone does not
    /// say they are done (as `release_after_gpu`).
    earlier: Vec<vmmate_metal::Completion>,
    value: u64,
    tex: Arc<Texture>,
    pool: Option<Arc<Pool>>,
    maps: Vec<TileMap>,
    /// Pools the texture no longer maps: let go once the mapping ran.
    _retire: Vec<Arc<Pool>>,
}

/// The executor's reserved-texture state.
#[derive(Default)]
pub(crate) struct Tiles {
    /// The next `CreateTexture2D`'s reservation: (resource, tile, packed mip).
    reserve: Option<(u32, (u32, u32), u32)>,
    textures: HashMap<u32, Reserved>,
    worker: Option<Sender<Job>>,
    set: Option<Set>,
}

impl Tiles {
    /// The residency set of tile memory (attached to the executor's queue, its async compute
    /// lane's `lane` and the tile queue).
    fn set(
        &mut self,
        device: &Device,
        queue: &vmmate_metal::Queue,
        lane: Option<&vmmate_metal::Queue>,
    ) -> Option<Set> {
        if self.set.is_none() {
            let s = device.new_residency_set(16).ok()?;
            queue.add_residency_set(&s);
            if let Some(q) = lane {
                q.add_residency_set(&s);
            }
            self.set = Some(Arc::new(Mutex::new(s)));
        }
        self.set.clone()
    }

    /// The residency set of tile memory, once made (the native-list side adds it to its MTL4
    /// queue: `d12n::glue`).
    pub(crate) fn residency(&self) -> Option<&Arc<Mutex<ResidencySet>>> {
        self.set.as_ref()
    }

    /// What the executor knew of texture `id` (Destroy): its memory (tail, mapped pools) goes
    /// once the GPU is done with the texture.
    pub(crate) fn forget(&mut self, id: u32) -> Option<Box<dyn Send>> {
        let r = self.textures.remove(&id)?;
        Some(Box::new((r.tail, r.pools)))
    }
}

/// Metal's fit to D3D12's `tile` for `format`: the 64 KiB page when its shape is D3D12's, else
/// four 16 KiB tiles.
fn fit_of(device: &Device, ty: TextureType, format: PixelFormat, tile: (u32, u32)) -> Option<Fit> {
    let shape = |page| {
        let (w, h, _) = device.sparse_tile_size(ty, format, 1, page);
        (w, h)
    };
    vmmate_gpucmd::tiles::fit(tile, shape(SparsePage::K64), shape(SparsePage::K16))
}

fn page_of(fit: Fit) -> SparsePage {
    match fit.page {
        Page::K16 => SparsePage::K16,
        Page::K64 => SparsePage::K64,
    }
}

/// Mapping records the tile thread may be behind by before the executor waits for it.
const MAX_PENDING: u64 = 64;

/// How long the tile thread waits for the batch before a mapping (and backpressure waits for it):
/// after the last sign of life, longer than a held commit.
const TILE_GATE_WAIT: Duration = vmmate_metal::hold::SETTLE.saturating_add(Duration::from_secs(2));

/// Metal tiles covering `level` of a `size` texture whose Metal tile is `m` texels.
fn metal_grid(size: (u32, u32), level: u32, m: (u32, u32)) -> (u32, u32) {
    let dim = |v: u32| (v >> level).max(1);
    (dim(size.0).div_ceil(m.0), dim(size.1).div_ceil(m.1))
}

impl Executor {
    /// The worker that maps (made on first use); None when Metal cannot give it a queue.
    fn tile_worker(&mut self) -> Option<Sender<Job>> {
        static FAILED: AtomicBool = AtomicBool::new(false);
        if self.tiles.worker.is_none() {
            let made = (|| {
                let queue = self.device.new_tile_queue()?;
                let tile_event = self.device.new_shared_event()?;
                let lane = self.lanes.as_deref().map(|l| l.parked_queue());
                let set = self
                    .tiles
                    .set(&self.device, &self.queue, lane)
                    .ok_or("no residency set")?;
                queue.add_residency_set(&*set.lock().map_err(|_| "residency set lock")?);
                Ok::<_, String>((queue, tile_event))
            })();
            self.n12_tiles();
            let (queue, tile_event) = match made {
                Ok(m) => m,
                Err(e) => {
                    once(&FAILED, &format!("no tile queue: {e} (mappings ignored)"));
                    return None;
                }
            };
            let exec = self.event.retained();
            let signal = tile_event.retained();
            let (tx, rx) = channel::<Job>();
            let spawned = std::thread::Builder::new()
                .name("vmmate-tiles".into())
                .spawn(move || {
                    static LATE: AtomicBool = AtomicBool::new(false);
                    static BAD: AtomicBool = AtomicBool::new(false);
                    let gate = TILE_GATE_WAIT;
                    // mapped jobs whose texture and pools stay alive until their value is reached
                    let mut held: VecDeque<Job> = VecDeque::new();
                    loop {
                        let reached = signal.signaled_value();
                        while held.front().is_some_and(|j| j.value <= reached) {
                            held.pop_front();
                        }
                        let job = match rx.recv_timeout(gate) {
                            Ok(j) => j,
                            Err(RecvTimeoutError::Timeout) => continue,
                            Err(RecvTimeoutError::Disconnected) => break,
                        };
                        // a stuck GPU never gets there: map anyway after the bound
                        let done = vmmate_metal::hold::wait_event(&exec, job.after, gate)
                            && job.earlier.iter().all(|c| {
                                c.wait_for(gate.max(vmmate_metal::hold::handed_limit()))
                                    .is_some()
                            });
                        if !done {
                            once(&LATE, "the batch before a mapping did not finish in time");
                        }
                        let heap = job.pool.as_ref().map(|p| &p.heap);
                        if let Err(e) = queue.update_mappings(&job.tex, heap, &job.maps) {
                            once(&BAD, &e);
                        }
                        queue.signal(&signal, job.value);
                        held.push_back(job);
                    }
                    if let Some(last) = held.back() {
                        let _ = signal.wait(last.value, gate);
                    }
                });
            if spawned.is_err() {
                once(&FAILED, "no tile thread (mappings ignored)");
                return None;
            }
            self.copies.tiles.event = Some(tile_event);
            self.tiles.worker = Some(tx);
        }
        self.tiles.worker.clone()
    }

    /// Queues `maps` of `tex` after the work encoded so far (committed here); later buffers
    /// wait for them.
    fn map_tiles(
        &mut self,
        tex: Arc<Texture>,
        pool: Option<Arc<Pool>>,
        maps: Vec<TileMap>,
        retire: Vec<Arc<Pool>>,
    ) {
        if maps.is_empty() {
            return;
        }
        let Some(tx) = self.tile_worker() else {
            return;
        };
        self.commit();
        // a flood of records waits (bounded) for the tile thread rather than queueing
        // without limit
        let gate = &self.copies.tiles;
        if let Some(e) = &gate.event
            && gate.last > e.signaled_value() + MAX_PENDING
        {
            static BEHIND: AtomicBool = AtomicBool::new(false);
            let bound = TILE_GATE_WAIT;
            if !vmmate_metal::hold::wait_event(e, gate.last - MAX_PENDING, bound) {
                once(&BEHIND, "the tile thread is behind");
            }
        }
        let value = self.copies.tiles.last + 1;
        let job = Job {
            after: self.serial,
            earlier: self.early.iter().map(|(c, _)| c.retained()).collect(),
            value,
            tex,
            pool,
            maps,
            _retire: retire,
        };
        if tx.send(job).is_err() {
            static GONE: AtomicBool = AtomicBool::new(false);
            once(&GONE, "the tile thread ended");
            return;
        }
        self.copies.tiles.last = value;
    }

    /// The tile heap of `bytes` (64 KiB pages), charged to the stream's heap budget.
    fn new_pool(&mut self, bytes: u64, shared: Option<Heap>) -> Result<Pool, String> {
        let lane = self.lanes.as_deref().map(|l| l.parked_queue());
        let set = self.tiles.set(&self.device, &self.queue, lane);
        self.n12_tiles();
        let (heap, charged, tiles) = match shared {
            // never more tiles than the heap Metal made holds
            Some(h) => {
                let tiles = bytes.min(h.size() as u64) / TileRun::TILE_BYTES;
                (h, None, tiles)
            }
            None => {
                let tiles = bytes / TileRun::TILE_BYTES;
                let bytes = tiles * TileRun::TILE_BYTES;
                if tiles == 0 || bytes > crate::MAX_HEAP_BYTES {
                    return Err(format!("tile pool of {bytes} bytes"));
                }
                if !self.heap_budget.reserve(bytes) {
                    return Err(format!(
                        "over the stream's heap budget {:?}",
                        self.heap_budget.live()
                    ));
                }
                match self.device.new_tile_heap(bytes as usize, SparsePage::K64) {
                    Ok(h) => (h, Some((self.heap_budget.clone(), bytes)), tiles),
                    Err(e) => {
                        self.heap_budget.release(bytes);
                        return Err(e);
                    }
                }
            }
        };
        if let Some(s) = set.as_ref().and_then(|s| s.lock().ok()) {
            s.add_heap(&heap);
            s.commit();
        }
        Ok(Pool {
            heap,
            tiles,
            charged,
            set,
        })
    }

    /// `Ext::TilePool`: tile memory `id` of `size` bytes (whole 64 KiB tiles), sharing the
    /// memory of `CreateHeap` heap `heap` when that has some.
    pub(crate) fn tile_pool(
        &mut self,
        op: u16,
        id: u32,
        size: u64,
        heap: u32,
    ) -> Result<(), ExecError> {
        self.fresh(op, id)?;
        // off: the id names tile memory without memory (identical to an executor without tiles)
        if !supported(&self.device) {
            self.objects.insert(id, Object::TilePool(None));
            return Ok(());
        }
        let shared = match self.objects.get(&heap) {
            Some(Object::Heap(Some(h))) if h.heap.sparse_page().is_some() => Some(h.heap.clone()),
            _ => None,
        };
        let pool = match self.new_pool(size, shared) {
            Ok(p) => Some(Arc::new(p)),
            Err(e) => {
                static SEEN: AtomicBool = AtomicBool::new(false);
                once(&SEEN, &format!("{e}: its tiles stay unmapped"));
                None
            }
        };
        self.objects.insert(id, Object::TilePool(pool));
        Ok(())
    }

    /// `Ext::ReserveTexture`: the next `CreateTexture2D` of `resource` is reserved.
    pub(crate) fn reserve_texture(&mut self, resource: u32, tile: (u32, u32), packed_mip: u32) {
        if supported(&self.device) {
            self.tiles.reserve = Some((resource, tile, packed_mip));
        }
    }

    /// The placement sparse texture for `id` when the next create is a reservation and Metal
    /// tiles it; else None (full storage: the reservation is still recorded, its mappings are
    /// ignored). `desc` is the dense texture's description.
    pub(crate) fn new_reserved(&mut self, id: u32, desc: &TextureDesc) -> Option<Texture> {
        let (res, tile, packed_mip) = self.tiles.reserve.take()?;
        if res != id {
            return None;
        }
        let mut r = Reserved {
            tile,
            fit: None,
            size: (desc.width, desc.height),
            slices: desc.slices,
            packed_mip: packed_mip.min(desc.levels),
            tail: None,
            tail_maps: Vec::new(),
            pools: HashMap::new(),
            mapped: None,
        };
        let made = self.sparse_texture(desc, &mut r);
        static FULL: AtomicBool = AtomicBool::new(false);
        let tex = match made {
            Ok(t) => Some(t),
            Err(e) => {
                once(&FULL, &format!("full storage: {e}"));
                r.fit = None;
                r.tail = None;
                r.tail_maps.clear();
                None
            }
        };
        self.tiles.textures.insert(id, r);
        tex
    }

    fn sparse_texture(&mut self, desc: &TextureDesc, r: &mut Reserved) -> Result<Texture, String> {
        if !supported(&self.device) {
            return Err("placement sparse textures are off".into());
        }
        // a sparse texture nothing can map would read unmapped tiles: full storage instead
        if self.tile_worker().is_none() {
            return Err("no tile queue".into());
        }
        if !matches!(desc.ty, TextureType::D2 | TextureType::D2Array) || desc.samples != 1 {
            return Err(format!("{:?} textures", desc.ty));
        }
        let fit = fit_of(&self.device, desc.ty, desc.format, r.tile)
            .ok_or_else(|| format!("no Metal tile of {:?} tiles {:?}", desc.format, r.tile))?;
        let page = page_of(fit);
        let mut d = *desc;
        d.storage = vmmate_metal::StorageMode::Private;
        d.usage = d.usage | TextureUsage::PIXEL_FORMAT_VIEW;
        d.cpu_optimized = false;
        let tex = self.device.new_placement_sparse_texture(&d, page)?;
        let (first_tail, tail_bytes) = tex.sparse_tail();
        if first_tail < r.packed_mip {
            return Err(format!(
                "Metal's mip tail starts at {first_tail}, D3D12 packs from {}",
                r.packed_mip
            ));
        }
        // the packed levels: whole Metal grids up to Metal's tail, then the tail itself
        let m = (r.tile.0 / fit.rx, r.tile.1 / fit.ry);
        let mut tiles: u64 = 0;
        let mut maps = Vec::new();
        for slice in 0..d.slices {
            for level in r.packed_mip..first_tail {
                let (w, h) = metal_grid(r.size, level, m);
                maps.push(TileMap {
                    level,
                    slice,
                    x: 0,
                    y: 0,
                    w,
                    h,
                    heap_offset: Some(tiles),
                });
                tiles += u64::from(w) * u64::from(h);
            }
            if first_tail < d.levels {
                // the tail's tiles in a row from its first level's origin (Metal's layout of
                // the tail is opaque: an M-TR1 probe)
                let n = tail_bytes.div_ceil(page.bytes()).max(1);
                maps.push(TileMap {
                    level: first_tail,
                    slice,
                    x: 0,
                    y: 0,
                    w: u32::try_from(n).map_err(|_| "Metal's mip tail size")?,
                    h: 1,
                    heap_offset: Some(tiles),
                });
                tiles += n;
            }
        }
        if !maps.is_empty() {
            let bytes = (tiles * page.bytes()).div_ceil(TileRun::TILE_BYTES) * TileRun::TILE_BYTES;
            r.tail = Some(Arc::new(self.new_pool(bytes, None)?));
            r.tail_maps = maps;
        }
        r.mapped = Some(
            Mapped::new(r.size, r.tile, r.packed_mip, d.slices)
                .ok_or("more standard tiles than the executor tracks")?,
        );
        r.fit = Some(fit);
        Ok(tex)
    }

    /// Maps texture `id`'s packed levels (made by [`Executor::new_reserved`]) once it is
    /// `tex`.
    pub(crate) fn map_tail(&mut self, id: u32, tex: &Arc<Texture>) {
        let Some(r) = self.tiles.textures.get_mut(&id) else {
            return;
        };
        let maps = std::mem::take(&mut r.tail_maps);
        let pool = r.tail.clone();
        self.map_tiles(tex.clone(), pool, maps, Vec::new());
    }

    /// `Ext::TileMappings`: `runs` of reserved texture `resource` to pool `pool` (0: unmaps),
    /// after the work encoded so far. A record that does not fit the texture or the pool is
    /// dropped whole (the producer validated it: it is corrupt).
    pub(crate) fn tile_mappings(
        &mut self,
        resource: u32,
        pool: u32,
        runs: impl Iterator<Item = TileRun>,
    ) -> Result<(), ExecError> {
        static UNKNOWN: AtomicBool = AtomicBool::new(false);
        static BAD: AtomicBool = AtomicBool::new(false);
        static FULL: AtomicBool = AtomicBool::new(false);
        let Some(r) = self.tiles.textures.get(&resource) else {
            once(
                &UNKNOWN,
                "mappings of a texture that is not reserved: dropped",
            );
            return Ok(());
        };
        let Some(fit) = r.fit else {
            once(&FULL, "mappings of a fully backed texture: ignored");
            return Ok(());
        };
        let Some(Object::Texture(tex, _)) = self.objects.get(&resource) else {
            return Ok(());
        };
        let tex = tex.clone();
        let p = match (pool, self.objects.get(&pool)) {
            (0, _) => None,
            (_, Some(Object::TilePool(Some(p)))) => Some(p.clone()),
            _ => {
                once(&UNKNOWN, "mappings to tile memory that has none: dropped");
                return Ok(());
            }
        };
        let pool_tiles = p.as_ref().map_or(0, |p| p.tiles);
        let runs: Vec<TileRun> = runs.collect();
        let mut maps = Vec::new();
        for &run in &runs {
            if run.level >= r.packed_mip || run.slice >= r.slices {
                once(&BAD, "a mapping outside the standard tiles: record dropped");
                return Ok(());
            }
            let grid = (
                (r.size.0 >> run.level) / r.tile.0,
                (r.size.1 >> run.level) / r.tile.1,
            );
            let Some(regions) = vmmate_gpucmd::tiles::regions(&run, grid, fit, pool_tiles) else {
                once(
                    &BAD,
                    "a mapping outside the texture or the pool: record dropped",
                );
                return Ok(());
            };
            maps.extend(regions.map(|g| TileMap {
                level: run.level,
                slice: run.slice,
                x: g.x,
                y: g.y,
                w: g.w,
                h: g.h,
                heap_offset: g.heap_offset,
            }));
        }
        // the pools this texture keeps: the new one while it backs a tile, none it left
        let mut retire = Vec::new();
        if let Some(r) = self.tiles.textures.get_mut(&resource)
            && let Some(m) = r.mapped.as_mut()
        {
            for gone in m.apply(pool, &runs) {
                retire.extend(r.pools.remove(&gone));
            }
            if let Some(p) = &p
                && m.count(pool) > 0
            {
                r.pools.entry(pool).or_insert_with(|| p.clone());
            }
        }
        self.map_tiles(tex, p, maps, retire);
        Ok(())
    }
}
