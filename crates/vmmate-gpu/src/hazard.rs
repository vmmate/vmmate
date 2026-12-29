//! ER2 hazard ranges (docs/designs/gpu-hazard-ranges.md, `VMMATE_GPU_HAZARD_RANGES`): the
//! upload prologue and the tessellation hoist compare memory, not texture objects.
//!
//! - **Placed uploads.** An upload into a placed texture hoists when its heap bytes overlap
//!   no placed texture the batch referenced (`passes::Batch` keeps their ranges), unless the
//!   batch referenced a placement sparse texture.
//! - **Heap draws.** A draw through descriptor heaps records the heaps it read in the batch
//!   (at most [`crate::passes::BATCH_HEAPS`], else the batch is opaque as before); an upload
//!   hoists only when none of them names the texture or an alias of it. A heap's index
//!   (`dheap::DescHeap::named`) holds everything its live records name and the records
//!   overwritten since, until the command buffers that may read them complete, so it covers
//!   what the batch's draws read.
//! - **Tessellation attachment check.** A hoisted pre-pass runs before the pass's earlier
//!   draws; it splits instead when its vertex or hull stage may read one of the pass's
//!   attachments or an alias (bound shader resources, their descriptor heaps).
//! - **Mid-pass commits.** A commit inside a pass starts a batch that has not seen the pass's
//!   bindings: nothing more hoists until the next pass; a pass whose `BeginPass` committed
//!   (the tessellation history) references its attachments again.
//!
//! `2` keeps only the hazard fixes (the attachment check and the mid-pass commit), not the new
//! hoists.

use crate::Executor;
use vmmate_gpucmd::hazard::Mem;
use vmmate_metal::Texture;

/// `VMMATE_GPU_HAZARD_RANGES`: `0` off (the kill switch), `1` on (the default since the all-on
/// build), `2` only the hazard fixes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Off,
    On,
    Fixes,
}

impl Mode {
    pub(crate) fn parse(v: Option<&str>) -> Mode {
        match v.map(str::trim) {
            Some("1") | None => Mode::On,
            Some("2") => Mode::Fixes,
            _ => Mode::Off,
        }
    }

    pub(crate) fn from_env() -> Mode {
        Mode::parse(std::env::var("VMMATE_GPU_HAZARD_RANGES").ok().as_deref())
    }

    /// Placed uploads and uploads after heap draws may hoist.
    pub(crate) fn hoists(self) -> bool {
        self == Mode::On
    }

    /// The tessellation attachment check and the mid-pass commit rule.
    pub(crate) fn fixes(self) -> bool {
        self != Mode::Off
    }
}

/// What ER2 did (cumulative; `Stats::er2`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Er2Stats {
    /// Uploads into placed textures hoisted into the prologue.
    pub hoist_placed: u64,
    /// Uploads hoisted after a draw of the batch read descriptor heaps.
    pub hoist_after_heap_draw: u64,
    /// Uploads not hoisted: a placed texture's bytes may overlap the batch's, or a heap the
    /// batch's draws read names the texture or an alias.
    pub range_refusals: u64,
    pub heap_refusals: u64,
    /// Tessellated pre-passes that would have hoisted but may read their pass's attachment.
    pub tess_feedback_splits: u64,
    /// Commits inside a pass (the next uploads of the pass do not hoist).
    pub midpass_commits: u64,
}

/// ER2 events (the `tbdr er2` line's columns).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    HoistPlaced,
    HoistAfterHeapDraw,
    RangeRefusal,
    HeapRefusal,
    TessFeedback,
    MidpassCommit,
}

/// A draw read the descriptor heaps of heap-table stages `stages` (`dheap` indices): with
/// ER2 the batch keeps them, else it turns opaque. (Fields, not the executor: the draw path
/// holds its encoder borrowed.)
pub(crate) fn batch_heap_draw(
    batch: &mut crate::passes::Batch,
    heaps: &crate::dheap::Heaps,
    mode: Mode,
    stages: &[usize],
) {
    if !mode.hoists() {
        batch.opaque = true;
        return;
    }
    let read: Vec<(u32, u64)> = stages
        .iter()
        .flat_map(|&si| heaps.stage_heaps(si))
        .filter_map(|id| heaps.map.get(&id).map(|h| (id, h.uid())))
        .collect();
    batch.heap_draw(&read);
}

/// The textures a pass attaches: each attachment's parent (its view where none is recorded).
fn attachments(p: &crate::Pass) -> impl Iterator<Item = &Texture> {
    let colors = (0..p.count).filter_map(|i| p.parents[i].as_deref().or(p.targets[i].as_deref()));
    colors.chain(p.depth_parent.as_deref().or(p.depth.as_deref()))
}

/// The memory of texture `t` (a view's is its root's): placement sparse, bytes of a
/// placement heap, or its own.
pub(crate) fn mem(t: &Texture) -> Mem<usize> {
    if t.is_sparse() {
        return Mem::Sparse;
    }
    match t.placement() {
        Some((heap, offset, len)) => Mem::Placed {
            heap,
            start: offset as u64,
            end: offset.saturating_add(len) as u64,
        },
        None => Mem::Own(t.root()),
    }
}

impl Executor {
    /// Whether an upload into parent texture `t` may go into the batch's prologue: nothing in
    /// the batch references it (`passes`), and with ER2 neither its heap bytes nor a heap the
    /// batch's draws read; without ER2 a placed texture never hoists.
    pub(crate) fn upload_hoistable(&mut self, t: &Texture) -> bool {
        let untouched = self.passopt.hoist && !self.batch.touched(t);
        if !self.er2.hoists() {
            return untouched && !t.is_placed();
        }
        if !untouched {
            return false;
        }
        let bytes_free = !t.is_placed() || !self.batch.touched_bytes(t);
        let m = mem(t);
        let heaps_free = self
            .batch
            .heaps
            .iter()
            .all(|&(id, uid)| !self.heaps.names(id, uid, &m));
        let hoist = bytes_free && heaps_free;
        let after_heaps = !self.batch.heaps.is_empty();
        let s = &mut self.stats.er2;
        let mut note = |hit: bool, n: &mut u64, what: Event| {
            if hit {
                *n += 1;
                self.tbdr.note_er2(what);
            }
        };
        note(!bytes_free, &mut s.range_refusals, Event::RangeRefusal);
        note(
            bytes_free && !heaps_free,
            &mut s.heap_refusals,
            Event::HeapRefusal,
        );
        note(
            hoist && t.is_placed(),
            &mut s.hoist_placed,
            Event::HoistPlaced,
        );
        note(
            hoist && after_heaps,
            &mut s.hoist_after_heap_draw,
            Event::HoistAfterHeapDraw,
        );
        hoist
    }

    /// The tessellation hoist's attachment check (ER2): whether the next pre-pass may read
    /// one of the pass's attachments or an alias of one, through the vertex or hull stage's
    /// shader resources or (`vs_heaps`, `hs_heaps`: the stage reads heap ranges) their
    /// descriptor heaps.
    pub(crate) fn prepass_reads_attachment(&self, vs_heaps: bool, hs_heaps: bool) -> bool {
        let Some(pass) = self.pass.as_ref() else {
            return false;
        };
        let attachments: Vec<Mem<usize>> = attachments(pass).map(mem).collect();
        if attachments.is_empty() {
            return false;
        }
        let reads_slot = [0, crate::bind::HS_STAGE]
            .iter()
            .flat_map(|&s| self.bind.srvs[s].iter().flatten())
            .any(|t| {
                let m = mem(t);
                attachments.iter().any(|a| a.hits(&m))
            });
        if reads_slot {
            return true;
        }
        [(vs_heaps, 0), (hs_heaps, crate::dheap::HULL_HEAPS)]
            .into_iter()
            .filter(|&(on, _)| on)
            .flat_map(|(_, si)| self.heaps.stage_heaps(si))
            .any(|id| {
                let uid = self.heaps.map.get(&id).map_or(0, |h| h.uid());
                attachments.iter().any(|a| self.heaps.names(id, uid, a))
            })
    }

    /// A commit while a pass is open (ER2 fixes): the pass's next draws go into the new batch
    /// with the attachments and shader resources bound before it, so the new batch
    /// references them now (later bindings and heap draws are recorded as they come).
    pub(crate) fn er2_committed(&mut self) {
        if !self.er2.fixes() {
            return;
        }
        let Some(p) = &self.pass else {
            return;
        };
        for t in attachments(p) {
            self.batch.touch_root(t);
        }
        for t in self.bind.srvs.iter().flatten().flatten() {
            self.batch.touch_root(t);
        }
        for u in self.bind.uavs.iter().flatten() {
            if let Some(t) = u.parent.as_deref().or(u.texture.as_deref()) {
                self.batch.touch_root(t);
            }
        }
        self.stats.er2.midpass_commits += 1;
        self.tbdr.note_er2(Event::MidpassCommit);
    }

    /// A pass that opened its own encoder (its `BeginPass` may have committed the batch after
    /// its attachments were referenced): the batch references them again.
    pub(crate) fn er2_pass_opened(&mut self) {
        if !self.er2.fixes() {
            return;
        }
        if let Some(p) = &self.pass {
            for t in attachments(p) {
                self.batch.touch(t);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes() {
        assert_eq!(
            Mode::parse(None),
            Mode::On,
            "on by default since the all-on build"
        );
        assert_eq!(Mode::parse(Some("0")), Mode::Off);
        assert_eq!(Mode::parse(Some(" 1 ")), Mode::On);
        assert_eq!(Mode::parse(Some("2")), Mode::Fixes);
        assert!(Mode::On.hoists() && Mode::On.fixes());
        assert!(!Mode::Fixes.hoists() && Mode::Fixes.fixes());
        assert!(!Mode::Off.hoists() && !Mode::Off.fixes());
    }
}
