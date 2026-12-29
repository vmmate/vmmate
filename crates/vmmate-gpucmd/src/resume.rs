//! Resume avoidance (block ER1, docs/designs/gpu-resume.md): which resources each draw
//! touches, so the executor ends a render encoder for pixel-shader UAV writes only when the
//! next draw depends on them.
//!
//! Metal does not order fragment-stage writes to device memory between draws of one render
//! encoder, and a fragment-to-fragment barrier did not order them on Apple GPUs either, so a
//! draw after a UAV-writing draw used to end the encoder (a tile store, then a reload of
//! every attachment). D3D11 orders those writes only for later work that reads or writes the
//! written resources; DXVK inserts its barrier on that condition too. [`Tracker`] follows the
//! command stream and knows the resources bound to the graphics stages, by the producer's
//! resource id. [`Pending`] holds what the open encoder's draws wrote through UAVs and what
//! all of its draws touched: draws of one encoder run unordered against each other once
//! any of them writes device memory, so a draw splits when it touches a pending write (read
//! or write after write) or writes, through a UAV or stream output, anything an earlier draw
//! of the encoder touched (write after read; the first UAV-writing draw of an encoder
//! included, which never split before ER1 either). After a pass merged into the encoder through other
//! views of its textures (the executor's merge identity), its attachments may hold unstored
//! writes: a draw that reads one of them through another binding splits too (a read-only
//! depth view sampled as a shader resource).
//!
//! Aliasing is never resolved here, only detected: placed, reserved, shared and imported
//! textures and producer-memory buffers, a view the tracker never saw, a binding past the slot
//! cap, a destroyed or doubly created id, or descriptor heap tables on a graphics stage make a
//! footprint *opaque*, which conflicts with everything. A mistake in the conservative
//! direction costs a split; a missed alias would be a missed write, so every unknown is
//! opaque.
//!
//! Pure and allocation-light: one [`Tracker::observe`] per command, one
//! [`Tracker::conflict`] and one [`Tracker::note_draw`] per draw.

use crate::cmd::{ShaderStage, ViewDesc};
use crate::{Any, Cmd, Ext};
use alloc::vec::Vec;
use flat::{Bindings, Flat, IdMap, Store, Tree};

mod flat;

/// `VMMATE_GPU_RESUME`: `0` off (the kill switch), `1` on (the default since the all-on build),
/// `2` only the UAV rule, `3` only the merge
/// identity, `log` counts what `1` would do without changing anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    Log,
    On,
    Uav,
    Merge,
}

impl Mode {
    pub fn parse(v: Option<&str>) -> Mode {
        match v.map(str::trim) {
            Some("1") | None => Mode::On,
            Some("2") => Mode::Uav,
            Some("3") => Mode::Merge,
            Some("log") => Mode::Log,
            _ => Mode::Off,
        }
    }

    /// Splits after UAV writes follow [`Tracker::conflict`].
    pub fn uav(self) -> bool {
        matches!(self, Mode::On | Mode::Uav)
    }

    /// Passes merge through other views of the same textures.
    pub fn merge(self) -> bool {
        matches!(self, Mode::On | Mode::Merge)
    }
}

/// Why a draw must start a new encoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Split {
    /// It depends on a pending write, a pending write or read depends on it, or it reads an
    /// attachment of a pass merged by texture.
    Conflict,
    /// The pending writes or the draw's footprint are not known resource by resource.
    Opaque,
}

/// Binding tables (graphics stages only; compute work ends the render encoder anyway).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Table {
    /// Shader resources of a graphics stage (0 vertex, 1 pixel, 2 geometry, 3 hull, 4 domain).
    Srv(u8),
    Cb(u8),
    Vertex,
    Index,
    /// Pixel-shader UAVs (OMSetRenderTargetsAndUnorderedAccessViews).
    Uav,
    /// Stream-output targets (written by draws; not pass state).
    StreamOut,
    /// The pass's attachments (render target and depth views).
    Attachment,
}

impl Table {
    /// Slots are bounded by the decoder; this cap only keeps the maps small for any input.
    const MAX_SLOT: u32 = 256;

    /// The table holds view ids (else buffer ids).
    fn views(self) -> bool {
        matches!(self, Table::Srv(_) | Table::Uav | Table::Attachment)
    }

    /// Draws write what the table binds (UAVs, stream-output targets).
    fn writes(self) -> bool {
        matches!(self, Table::Uav | Table::StreamOut)
    }

    /// Reset by `BeginPass` (the recorder contract: passes are self-contained; the
    /// executor's `bind.reset` keeps stream-output targets).
    fn pass_state(self) -> bool {
        !matches!(self, Table::StreamOut)
    }
}

fn graphics(stage: ShaderStage) -> Option<u8> {
    match stage {
        ShaderStage::Vertex => Some(0),
        ShaderStage::Pixel => Some(1),
        ShaderStage::Geometry => Some(2),
        ShaderStage::Hull => Some(3),
        ShaderStage::Domain => Some(4),
        _ => None,
    }
}

/// An id that names nothing the tracker can resolve (a destroyed or doubly created object
/// still bound): opaque.
const STALE: u32 = u32::MAX;

/// One binding of a draw: the resource behind it (None: opaque) and whether the draw writes
/// it (UAVs, their counters, stream-output targets; attachments are ordered by raster order).
#[derive(Clone, Copy)]
struct Touch {
    res: Option<u32>,
    writes: bool,
    attachment: bool,
}

/// What the graphics stages have bound, by producer id (see the module docs).
pub struct Tracker(Inner);

/// The tracker on one of its stores (see `flat`): one branch per call.
enum Inner {
    Tree(Core<Tree>),
    Flat(Core<Flat>),
}

/// `$f` on the tracker's core, whichever its store.
macro_rules! on_core {
    ($inner:expr, $c:ident => $f:expr) => {
        match $inner {
            Inner::Tree($c) => $f,
            Inner::Flat($c) => $f,
        }
    };
}

impl Default for Tracker {
    fn default() -> Tracker {
        Tracker::new()
    }
}

impl Tracker {
    /// A tracker that walks every binding at each draw (on the flat store).
    pub fn new() -> Tracker {
        Tracker::with_cuts(false, true)
    }

    /// [`Tracker::new`] whose per-draw work follows only what changed (`incremental`);
    /// every decision is the same as the full walk's (tests: `incremental_matches_full`).
    pub fn with_incremental(incremental: bool) -> Tracker {
        Tracker::with_cuts(incremental, true)
    }

    /// `incremental` as in [`Tracker::with_incremental`]; `flat` keeps the bindings in arrays
    /// and the id maps in hash maps (`VMMATE_GPU_DRAWCOST` `er1flat`), else both in
    /// B-trees. Every decision is the same either way (tests: `flat_matches_tree`).
    pub fn with_cuts(incremental: bool, flat: bool) -> Tracker {
        Tracker(if flat {
            Inner::Flat(Core::new(incremental))
        } else {
            Inner::Tree(Core::new(incremental))
        })
    }

    /// Seeds every id map of the flat store, rehashing any existing entries (a no-op for the
    /// B-tree store).
    pub fn with_seed(mut self, seed: u64) -> Tracker {
        on_core!(&mut self.0, c => c.seed(seed));
        self
    }

    /// Follows one command (call it before the command executes, for every command).
    pub fn observe(&mut self, cmd: &Any<'_>) {
        on_core!(&mut self.0, c => c.observe(cmd))
    }

    /// Whether the pass that began last binds, slot by slot, the same subresources (resource,
    /// format, dimension, mip level, slice range) as the pass before it, every one of them
    /// known (the executor's merge by texture requires it).
    pub fn same_subresources(&self) -> bool {
        on_core!(&self.0, c => c.same_subresources)
    }

    /// A draw (reading `indirect`'s arguments when Some) is encoded into the open encoder
    /// (every draw, from the encoder's first): what it touches joins `p`'s reads (a later
    /// write in the encoder must not overtake it).
    pub fn note_draw(&mut self, p: &mut Pending, indirect: Option<u32>) {
        on_core!(&mut self.0, c => c.note_draw(p, indirect))
    }

    /// The draw being encoded wrote through the bound pixel-shader UAVs (and their counters):
    /// adds them to `p`'s writes and the draw's bindings to its reads.
    pub fn uav_writes(&mut self, p: &mut Pending) {
        on_core!(&mut self.0, c => c.uav_writes(p))
    }

    /// Whether the next draw (reading `indirect`'s arguments when Some) must start a new
    /// encoder because of what the encoder's draws wrote and touched (`p`).
    pub fn conflict(&self, p: &Pending, indirect: Option<u32>) -> Option<Split> {
        on_core!(&self.0, c => c.conflict(p, indirect))
    }
}

/// The tracker's state, its id maps and bindings in store `S`.
#[derive(Default)]
struct Core<S: Store> {
    /// View (SRV, RTV, DSV, UAV) id -> the resource it was cut from, and that resource's
    /// generation then.
    views: S::Map<(u32, u32)>,
    /// Shader-resource, render-target and depth view id -> its subresource range.
    subs: S::Map<ViewDesc>,
    /// The attachments of the last pass and the one before it, by slot (the subresource each
    /// view names, with its resolved resource; None when unbound), and whether each was known
    /// slot by slot.
    pass_now: Vec<Option<ViewDesc>>,
    pass_prev: Vec<Option<ViewDesc>>,
    pass_known: bool,
    same_subresources: bool,
    /// Resource id -> generation, bumped when the id is destroyed: a view made before names an
    /// object the tracker no longer knows (the executor keeps it alive while bound).
    gens: S::Map<u32>,
    /// UAV view id -> the buffer its counter lives in (`Ext::UavCounter`).
    counters: S::Map<u32>,
    /// Resources whose memory another id or the producer can reach: placed and reserved
    /// resources (heap or tile memory), shared and imported textures, producer-memory buffers.
    aliased: S::Map<()>,
    bound: S::Bound,
    /// A binding past [`Table::MAX_SLOT`] was made: footprints are opaque until the next pass.
    overflow: bool,
    /// Graphics stages with descriptor heap tables (`Ext::HeapTables`): their draws reach
    /// any resource of the heaps. Kept across passes, as the executor keeps the tables.
    heaps: u8,
    /// `VMMATE_GPU_DRAWCOST` `er1`: [`Tracker::note_draw`] adds only the bindings
    /// changed since the previous one, and [`Tracker::conflict`] reads [`Tracker::writers`].
    incremental: bool,
    /// Bumped by every change that can alter what an unchanged binding resolves to (views,
    /// generations, aliasing, counters, stale ids) or that resets bindings (a pass): a pending
    /// set noted at another epoch is rebuilt from every binding.
    epoch: u64,
    /// Bindings changed since the last [`Tracker::note_draw`] (incremental only), up to
    /// [`Core::MAX_CHANGED`]; past it `changed_all`.
    changed: Vec<(Table, u32)>,
    changed_all: bool,
    /// Bound pixel-shader UAV and stream-output entries (what can write).
    writers: u32,
    /// `Ext::PersistPass` (minor 1.40): graphics bindings persist across `BeginPass` (only
    /// `Table::Attachment` resets at `BeginPass`).
    persist_pass: bool,
}

impl<S: Store> Core<S> {
    /// Changed bindings remembered between two draws before a full rebuild is cheaper.
    const MAX_CHANGED: usize = 64;

    fn new(incremental: bool) -> Core<S> {
        Core {
            incremental,
            ..Core::default()
        }
    }

    fn seed(&mut self, seed: u64) {
        self.views.seed(seed);
        self.subs.seed(seed);
        self.gens.seed(seed);
        self.counters.seed(seed);
        self.aliased.seed(seed);
    }

    /// Something other than a plain binding changed (see `epoch`).
    fn invalidate(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
    }

    fn observe(&mut self, cmd: &Any<'_>) {
        match cmd {
            Any::Core(c) => self.core(c),
            Any::Ext(e) => self.ext(e),
        }
    }

    fn core(&mut self, c: &Cmd<'_>) {
        match *c {
            Cmd::CreateView { id, desc, .. } => {
                self.new_view(id, desc.resource);
                if !self.subs.contains(id) {
                    self.subs.insert(id, desc);
                }
            }
            Cmd::Destroy { id } => self.destroy(id),
            Cmd::BeginPass { colors, depth } => {
                if self.persist_pass {
                    self.bound.clear_attachments();
                } else {
                    self.bound.new_pass();
                    self.writers = self.bound.iter().filter(|(t, _)| t.writes()).count() as u32;
                    self.overflow = false;
                }
                self.invalidate();
                for (i, a) in colors.iter().enumerate() {
                    self.bind(Table::Attachment, i as u32, a.rtv);
                }
                self.bind(
                    Table::Attachment,
                    crate::cmd::limits::RENDER_TARGETS,
                    depth.dsv,
                );
                self.note_pass(colors.iter().map(|a| a.rtv).chain([depth.dsv]));
            }
            Cmd::SetVertexBuffers {
                start_slot,
                buffers,
            } => {
                for (i, b) in buffers.iter().enumerate() {
                    self.bind(Table::Vertex, start_slot.saturating_add(i as u32), b.buffer);
                }
            }
            Cmd::SetIndexBuffer { buffer, .. } => self.bind(Table::Index, 0, buffer),
            Cmd::SetConstantBuffer {
                stage,
                slot,
                buffer,
                ..
            } => {
                if let Some(s) = graphics(stage) {
                    self.bind(Table::Cb(s), slot, buffer);
                }
            }
            Cmd::SetConstantBytes { stage, slot, .. } => {
                if let Some(s) = graphics(stage) {
                    self.bind(Table::Cb(s), slot, 0);
                }
            }
            Cmd::SetShaderResources {
                stage,
                start_slot,
                views,
            } => {
                if let Some(s) = graphics(stage) {
                    for (i, v) in views.iter().enumerate() {
                        self.bind(Table::Srv(s), start_slot.saturating_add(i as u32), v);
                    }
                }
            }
            _ => {}
        }
    }

    fn ext(&mut self, e: &Ext<'_>) {
        match *e {
            Ext::CreateUnorderedAccessView { id, desc } => self.new_view(id, desc.resource),
            Ext::UavCounter { view, buffer, .. } => {
                // a bound view keeps the counter it was bound with (the executor snapshots
                // it at bind time): its bindings go opaque
                self.bound.stale(view);
                self.invalidate();
                if buffer == 0 {
                    self.counters.remove(view);
                } else {
                    self.counters.insert(view, buffer);
                }
            }
            Ext::Place { resource, .. }
            | Ext::ReserveTexture { resource, .. }
            | Ext::ShareTexture { id: resource, .. }
            | Ext::OpenSharedTexture { id: resource, .. }
            | Ext::BufferMemory {
                buffer: resource, ..
            } => {
                if self.aliased.insert(resource, ()).is_none() {
                    self.invalidate();
                }
            }
            Ext::ImportSurface { luma, chroma, .. } => {
                self.aliased.insert(luma, ());
                self.aliased.insert(chroma, ());
                self.invalidate();
            }
            Ext::SetUnorderedAccessViews {
                stage: ShaderStage::Pixel,
                start_slot,
                views,
                ..
            } => {
                for (i, v) in views.iter().enumerate() {
                    self.bind(Table::Uav, start_slot.saturating_add(i as u32), v);
                }
            }
            Ext::SetStreamOutputTargets { buffers, .. } => {
                for (i, b) in buffers.iter().enumerate() {
                    self.bind(Table::StreamOut, i as u32, *b);
                }
            }
            Ext::SetStreamOutputTargets12 { buffers, .. } => {
                for (i, b) in buffers.iter().enumerate() {
                    self.bind(Table::StreamOut, i as u32, *b);
                }
            }
            Ext::PersistPass { persist } => {
                self.bound.new_pass();
                self.writers = self.bound.iter().filter(|(t, _)| t.writes()).count() as u32;
                self.invalidate();
                self.overflow = false;
                self.persist_pass = persist;
            }
            Ext::HeapTables {
                stage,
                res,
                smp,
                bases,
            } => {
                if let Some(s) = graphics(stage) {
                    let bit = 1u8 << s;
                    if res != 0 || smp != 0 || !bases.is_empty() {
                        self.heaps |= bit;
                    } else {
                        self.heaps &= !bit;
                    }
                    self.invalidate();
                }
            }
            _ => {}
        }
    }

    /// A pass began on attachment views `ids` (colour slots, then depth).
    fn note_pass(&mut self, ids: impl Iterator<Item = u32>) {
        core::mem::swap(&mut self.pass_prev, &mut self.pass_now);
        let prev_known = self.pass_known;
        let mut now = core::mem::take(&mut self.pass_now);
        now.clear();
        let mut known = true;
        for id in ids {
            let sub = match (id, self.resolve(true, id), self.subs.get(id)) {
                (0, ..) => None,
                (_, Some(resource), Some(d)) => Some(ViewDesc { resource, ..d }),
                _ => {
                    known = false;
                    None
                }
            };
            now.push(sub);
        }
        self.same_subresources =
            known && prev_known && now == self.pass_prev && now.iter().any(Option::is_some);
        self.pass_now = now;
        self.pass_known = known;
    }

    fn new_view(&mut self, id: u32, resource: u32) {
        // a second create of a live id fails in the executor, which keeps the first object
        let r = if self.views.contains(id) {
            STALE
        } else {
            resource
        };
        let generation = self.gens.get(r).unwrap_or(0);
        self.views.insert(id, (r, generation));
        self.invalidate();
    }

    /// A destroyed id that is still bound names an object the tracker no longer knows (the
    /// executor may keep it alive while the id is reused): those bindings, and the views of a
    /// destroyed resource, go opaque.
    fn destroy(&mut self, id: u32) {
        self.views.remove(id);
        self.subs.remove(id);
        self.counters.remove(id);
        // (an id that aliased stays opaque: a live view may still reach that memory)
        self.bound.stale(id);
        let g = self.gens.get(id).unwrap_or(0);
        self.gens.insert(id, g.wrapping_add(1));
        self.invalidate();
    }

    fn bind(&mut self, t: Table, slot: u32, id: u32) {
        if slot >= Table::MAX_SLOT {
            self.overflow |= id != 0;
            return;
        }
        let was = self.bound.set(t, slot, id);
        if was == Some(id) {
            return;
        }
        if t.writes() {
            match (was.is_some(), id != 0) {
                (false, true) => self.writers += 1,
                (true, false) => self.writers -= 1,
                _ => {}
            }
        }
        if !self.incremental || id == 0 || self.changed_all {
            return;
        }
        if self.changed.len() < Self::MAX_CHANGED {
            self.changed.push((t, slot));
        } else {
            self.changed_all = true;
        }
    }

    /// Bound pixel-shader UAV and stream-output entries: a draw may write.
    fn writers(&self) -> bool {
        if self.incremental {
            self.writers != 0
        } else {
            self.touches(None).any(|t| t.writes)
        }
    }

    /// The touch of one bound entry.
    fn touch(&self, t: Table, id: u32) -> Touch {
        Touch {
            res: self.resolve(t.views(), id),
            writes: t.writes(),
            attachment: t == Table::Attachment,
        }
    }

    /// The resource behind a bound id: None when it may alias something else (opaque).
    fn resolve(&self, view: bool, id: u32) -> Option<u32> {
        let r = if view {
            let (r, generation) = self.views.get(id)?;
            if self.gens.get(r).unwrap_or(0) != generation {
                return None;
            }
            r
        } else {
            id
        };
        (r != STALE && !self.aliased.contains(r)).then_some(r)
    }

    /// Everything the next draw binds (reading `indirect`'s arguments when Some), with the
    /// bound UAVs' counters.
    fn touches(&self, indirect: Option<u32>) -> impl Iterator<Item = Touch> + '_ {
        let bound = self.bound.iter().map(|(t, id)| self.touch(t, id));
        let counters = self
            .bound
            .table(Table::Uav)
            .filter_map(|id| self.counters.get(id))
            .map(|c| Touch {
                res: self.resolve(false, c),
                writes: true,
                attachment: false,
            });
        let args = indirect.map(|b| Touch {
            res: self.resolve(false, b),
            writes: false,
            attachment: false,
        });
        bound.chain(counters).chain(args)
    }

    fn note_draw(&mut self, p: &mut Pending, indirect: Option<u32>) {
        if self.overflow || self.heaps != 0 {
            p.reads_opaque = true;
            p.noted = None;
            return;
        }
        // (incremental: the bindings already noted for this pending set are in it, and an
        // unchanged binding resolves as it did while the epoch holds)
        if self.incremental && p.noted == Some(self.epoch) && !self.changed_all {
            for &(t, slot) in &self.changed {
                let Some(id) = self.bound.get(t, slot) else {
                    continue;
                };
                p.add_touch(self.touch(t, id));
                if t == Table::Uav
                    && let Some(c) = self.counters.get(id)
                {
                    p.add_touch(Touch {
                        res: self.resolve(false, c),
                        writes: true,
                        attachment: false,
                    });
                }
            }
            if let Some(b) = indirect {
                p.add_touch(Touch {
                    res: self.resolve(false, b),
                    writes: false,
                    attachment: false,
                });
            }
        } else {
            for t in self.touches(indirect) {
                p.add_touch(t);
            }
        }
        if self.incremental {
            p.noted = Some(self.epoch);
            self.changed.clear();
            self.changed_all = false;
        }
    }

    fn uav_writes(&mut self, p: &mut Pending) {
        p.wrote = true;
        self.note_draw(p, None);
        if self.overflow || self.heaps != 0 {
            p.opaque = true;
        }
        for t in self.touches(None).filter(|t| t.writes) {
            match t.res {
                Some(r) => p.add(r),
                None => p.opaque = true,
            }
        }
    }

    fn conflict(&self, p: &Pending, indirect: Option<u32>) -> Option<Split> {
        // with nothing written or merged, only a draw that writes (a bound UAV or its counter,
        // stream output) can depend on the encoder's earlier draws: write after read
        if !p.active() && (!p.read_any() || !self.writers()) {
            return None;
        }
        if (p.wrote && p.opaque) || self.overflow || self.heaps != 0 {
            return Some(Split::Opaque);
        }
        let attachments: Vec<u32> = if p.merged {
            self.bound
                .table(Table::Attachment)
                .filter_map(|id| self.resolve(true, id))
                .collect()
        } else {
            Vec::new()
        };
        let mut hit = None;
        for t in self.touches(indirect) {
            let Some(r) = t.res else {
                if p.active() || t.writes {
                    return Some(Split::Opaque);
                }
                continue;
            };
            if t.writes && p.reads_opaque {
                return Some(Split::Opaque);
            }
            let after_write =
                (p.wrote && p.writes_have(r)) || (t.writes && p.reads.binary_search(&r).is_ok());
            let feedback = !t.attachment && attachments.contains(&r);
            if after_write || feedback {
                hit = Some(Split::Conflict);
            }
        }
        hit
    }
}

/// What the open render encoder's draws wrote through UAVs and stream output, and what all
/// its draws touched (cleared when it ends).
#[derive(Default, Clone, Debug)]
pub struct Pending {
    keys: Vec<u32>,
    opaque: bool,
    reads: Vec<u32>,
    reads_opaque: bool,
    /// A UAV draw was recorded, possibly writing nothing the tracker can name (an unbound
    /// declared UAV writes the executor's dummy).
    wrote: bool,
    /// A pass merged into the encoder through other views of its textures.
    merged: bool,
    /// The tracker epoch at which every binding of the encoder's draws so far was added
    /// (incremental tracking); None: rebuild at the next draw.
    noted: Option<u64>,
}

impl Pending {
    /// Written resources named one by one; past it the set is opaque.
    pub const MAX_KEYS: usize = 64;
    /// Read resources named one by one (every draw of the encoder adds its bindings); past it
    /// the set is opaque.
    pub const MAX_READS: usize = 256;

    /// A draw wrote GPU memory the tracker cannot name (stream output, heap UAVs, mesh draws).
    pub fn add_opaque(&mut self) {
        self.wrote = true;
        self.opaque = true;
        self.reads_opaque = true;
    }

    /// A draw read GPU memory the tracker cannot name (mesh draws: their object, mesh and
    /// pixel bindings are not followed): a later write in the encoder splits.
    pub fn add_opaque_reads(&mut self) {
        self.reads_opaque = true;
    }

    /// A UAV (or opaque) write was recorded in this encoder since it opened.
    pub fn wrote(&self) -> bool {
        self.wrote
    }

    /// A pass merged into the encoder through other views of its textures.
    pub fn merged(&self) -> bool {
        self.merged
    }

    /// A draw of the encoder touched something (named, or opaque).
    pub fn read_any(&self) -> bool {
        self.reads_opaque || !self.reads.is_empty()
    }

    /// A pass merged into the encoder through other views of its textures.
    pub fn merged_by_texture(&mut self) {
        self.merged = true;
    }

    /// The next draw needs [`Tracker::conflict`].
    pub fn active(&self) -> bool {
        self.wrote || self.merged
    }

    pub fn is_opaque(&self) -> bool {
        self.opaque
    }

    pub fn add(&mut self, r: u32) {
        self.wrote = true;
        if !insert(&mut self.keys, r, Pending::MAX_KEYS) {
            self.opaque = true;
        }
    }

    fn add_read(&mut self, r: u32) {
        if !insert(&mut self.reads, r, Pending::MAX_READS) {
            self.reads_opaque = true;
        }
    }

    fn add_touch(&mut self, t: Touch) {
        match t.res {
            Some(r) => self.add_read(r),
            None => self.reads_opaque = true,
        }
    }

    /// Whether a pending write may have reached resource `r`.
    pub fn contains(&self, r: u32) -> bool {
        self.writes_have(r)
    }

    fn writes_have(&self, r: u32) -> bool {
        self.opaque || self.keys.binary_search(&r).is_ok()
    }

    /// The encoder ended: Metal's hazard tracking orders everything after it.
    pub fn clear(&mut self) {
        self.keys.clear();
        self.reads.clear();
        self.opaque = false;
        self.reads_opaque = false;
        self.wrote = false;
        self.merged = false;
        self.noted = None;
    }
}

/// Inserts `r` into sorted `v`; false when `v` holds `max`.
fn insert(v: &mut Vec<u32>, r: u32, max: usize) -> bool {
    match v.binary_search(&r) {
        Ok(_) => true,
        Err(_) if v.len() >= max => false,
        Err(i) => {
            v.insert(i, r);
            true
        }
    }
}

#[cfg(test)]
mod tests;
