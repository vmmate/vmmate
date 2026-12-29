//! ER1 gpu-resume (docs/designs/gpu-resume.md): fewer render encoder splits.
//!
//! - **UAV splits.** A draw after a pixel-shader UAV-writing draw ended the render encoder (the
//!   pass resumes with Load), and an `EndPass` after one never lingered. With
//!   `VMMATE_GPU_RESUME=1` the writes are recorded in [`Pending`] (by resource, through
//!   [`vmmate_gpucmd::resume::Tracker`], or opaque) and a draw starts a new encoder only when
//!   it touches one of them; `EndPass` lingers, and the pending set survives a merge into the
//!   next pass (`bind.reset` clears `ps_wrote`, not the set). Mesh draws keep today's rule.
//! - **Merge identity.** A pass whose attachments are views of the same mip level and slices
//!   of the same textures as the lingering encoder's merges into it, even through other view
//!   objects.
//! - **Reasons.** A pass on the previous pass's textures that does not merge counts why
//!   (`Er1Stats`; the `VMMATE_GPU_STATS=2` trace says it on the encoder's line).
//!
//! `log` records and counts the same decisions and keeps today's behaviour.

use crate::{Executor, Pass};
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::Arc;
use vmmate_gpucmd::resume::{Mode, Pending, Split, Tracker};

/// What ER1 did (cumulative; `Stats::er1`). In `log` mode, what it would have done.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Er1Stats {
    /// Draws after pending UAV writes that continued the encoder.
    pub uav_kept: u64,
    /// Draws after pending UAV writes that started a new encoder: they touch a written
    /// resource, or the writes or the draw's resources are not known one by one.
    pub uav_split_conflict: u64,
    pub uav_split_opaque: u64,
    /// Draws with nothing written in the encoder yet that write (a bound UAV, its counter,
    /// stream output) what an earlier draw of the encoder read: a new encoder.
    pub first_write_splits: u64,
    /// EndPass after UAV writes that kept the encoder open for the next pass.
    pub uav_lingered: u64,
    /// Draws after a pass merged by texture that read one of its attachments through another
    /// binding (or whose bindings are not known one by one): a new encoder.
    pub feedback_splits: u64,
    /// Passes merged into the lingering encoder through other views of its textures.
    pub merged_by_parent: u64,
    /// Passes on the lingering pass's textures (same parents, layers, formats, size) that did
    /// not continue its encoder, by cause: other view objects, a commit ended it (a drain,
    /// Fence, Present), the UAV rule ended it at EndPass, another command ended it, the pass
    /// clears an attachment.
    pub unmerged_view: u64,
    pub unmerged_commit: u64,
    pub unmerged_uav: u64,
    pub unmerged_ended: u64,
    pub unmerged_clear: u64,
}

/// Why a pass on the previous pass's textures opened its own encoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unmerged {
    View,
    Commit,
    Uav,
    Ended,
    Clear,
}

impl Unmerged {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Unmerged::View => "other views",
            Unmerged::Commit => "commit",
            Unmerged::Uav => "uav split at EndPass",
            Unmerged::Ended => "an op ended it",
            Unmerged::Clear => "clear load",
        }
    }
}

pub(crate) struct Er1 {
    pub mode: Mode,
    pub tracker: Tracker,
    pub pending: Pending,
    /// The arguments buffer of the indirect draw being executed (its wire id).
    pub indirect: Option<u32>,
    /// The last EndPass did not linger because of UAV writes (Off and Log only).
    pub endpass_uav: bool,
    /// A commit ended the lingering encoder.
    pub commit_ended: bool,
}

impl Er1 {
    pub(crate) fn from_env() -> Er1 {
        let seed = RandomState::new().hash_one(0u64);
        Er1 {
            mode: Mode::parse(std::env::var("VMMATE_GPU_RESUME").ok().as_deref()),
            tracker: Tracker::with_cuts(
                crate::drawcost::on(crate::drawcost::Cut::Er1),
                crate::drawcost::on(crate::drawcost::Cut::Er1Flat),
            )
            .with_seed(seed),
            pending: Pending::default(),
            indirect: None,
            endpass_uav: false,
            commit_ended: false,
        }
    }
}

/// Same attachments by texture: per slot the same parent, layers, pixel format and view size
/// (each view's own: the pass is the smallest attachment's size, so a larger attachment's
/// mip level shows only in its own), and the same pass size, sample count and depth range.
/// The executor also requires the tracker's [`Tracker::same_subresources`]: the views name
/// the same mip level and slices by their descriptions.
pub(crate) fn same_parents(a: &Pass, b: &Pass) -> bool {
    type Tex = Option<Arc<vmmate_metal::Texture>>;
    let same = |p: &Tex, q: &Tex| match (p, q) {
        (None, None) => true,
        (Some(p), Some(q)) => Arc::ptr_eq(p, q),
        _ => false,
    };
    let fmt = |t: &Tex| t.as_ref().map(|t| t.format());
    // each view's own size (its mip level's): the pass size is the smallest attachment's
    let size = |t: &Tex| t.as_ref().map(|t| (t.width(), t.height()));
    // a view without a recorded parent (never: RTVs and DSVs are views) compares by nothing
    let known = |p: &Pass| {
        (0..p.count).all(|i| p.parents[i].is_some() == p.targets[i].is_some())
            && p.depth_parent.is_some() == p.depth.is_some()
    };
    known(a)
        && known(b)
        && a.count == b.count
        && (a.width, a.height, a.samples, a.depth_unorm)
            == (b.width, b.height, b.samples, b.depth_unorm)
        && (0..a.count).all(|i| {
            same(&a.parents[i], &b.parents[i])
                && a.layers[i] == b.layers[i]
                && fmt(&a.targets[i]) == fmt(&b.targets[i])
                && size(&a.targets[i]) == size(&b.targets[i])
        })
        && same(&a.depth_parent, &b.depth_parent)
        && a.depth_layers == b.depth_layers
        && fmt(&a.depth) == fmt(&b.depth)
        && size(&a.depth) == size(&b.depth)
        && (a.count > 0 || a.depth.is_some())
}

impl Executor {
    /// ER1 records and counts (any mode but `0`).
    pub(crate) fn er1_active(&self) -> bool {
        self.passopt.resume && self.er1.mode != Mode::Off
    }

    /// The UAV rule changes what is encoded (`1` or `2`).
    pub(crate) fn er1_uav_on(&self) -> bool {
        self.passopt.resume && self.er1.mode.uav()
    }

    /// Merging by texture changes what is encoded (`1` or `3`).
    pub(crate) fn er1_merge_on(&self) -> bool {
        self.passopt.resume && self.er1.mode.merge()
    }

    /// Whether the draw about to be encoded must end the open render encoder: because of
    /// pixel-shader UAV writes earlier in it, or (after a pass merged by texture) because it
    /// reads an attachment through another binding. Call with the encoder open.
    pub(crate) fn uav_split(&mut self) -> bool {
        let legacy = self.bind.ps_wrote;
        let p = &self.er1.pending;
        if !self.er1_active() || (!legacy && !p.active() && !p.read_any()) {
            return legacy;
        }
        let wrote = p.wrote();
        // every draw that sets ps_wrote records its writes; one that did not is split
        let split = if legacy && !wrote {
            Some(Split::Opaque)
        } else {
            self.er1.tracker.conflict(p, self.er1.indirect)
        };
        let s = &mut self.stats.er1;
        match split {
            None if !wrote && !legacy => {}
            Some(_) if !wrote && !legacy && p.merged() => s.feedback_splits += 1,
            Some(_) if !wrote && !legacy => s.first_write_splits += 1,
            None => s.uav_kept += 1,
            Some(Split::Conflict) => s.uav_split_conflict += 1,
            Some(Split::Opaque) => s.uav_split_opaque += 1,
        }
        if wrote || legacy {
            self.tbdr.note_er1(split);
        }
        if self.er1_uav_on() {
            split.is_some()
        } else if self.er1_merge_on() {
            legacy || split.is_some()
        } else {
            legacy
        }
    }

    /// The mesh draw path keeps today's split rule, and splits too while anything ER1
    /// recorded is pending (a merge clears `ps_wrote`, not the pending set).
    pub(crate) fn mesh_split(&self) -> bool {
        self.bind.ps_wrote || (self.er1_active() && self.er1.pending.active())
    }

    /// The render encoder ended or another one opened: Metal orders encoders (hazard tracking,
    /// or G1's fences for untracked resources).
    pub(crate) fn er1_encoder_ended(&mut self) {
        self.er1.pending.clear();
    }

    /// EndPass with UAV writes in the encoder: whether it may linger for the next pass.
    pub(crate) fn er1_linger_after_uav(&mut self) -> bool {
        if !self.er1_active() {
            return false;
        }
        self.stats.er1.uav_lingered += 1;
        let on = self.er1_uav_on();
        self.er1.endpass_uav = !on;
        on
    }

    /// BeginPass of `next` after `prev` (`same_views`: the same view objects; `lingering`:
    /// the previous pass's encoder is open): whether it may continue that encoder through
    /// other views of the same textures, and otherwise, when it is on the same textures, why
    /// it does not continue it.
    pub(crate) fn er1_begin_pass(
        &mut self,
        prev: Option<&Pass>,
        next: &Pass,
        same_views: bool,
        lingering: bool,
    ) -> (bool, Option<Unmerged>) {
        let endpass_uav = std::mem::take(&mut self.er1.endpass_uav);
        let commit = std::mem::take(&mut self.er1.commit_ended);
        if !self.er1_active() {
            return (false, None);
        }
        if !(prev.is_some_and(|p| same_parents(p, next)) && self.er1.tracker.same_subresources()) {
            return (false, None);
        }
        let by_parent = !same_views && self.er1_merge_on();
        let why = if !next.loads_only() {
            Some(Unmerged::Clear)
        } else if lingering && (same_views || by_parent) {
            None
        } else if !same_views && !by_parent {
            Some(Unmerged::View)
        } else if endpass_uav {
            Some(Unmerged::Uav)
        } else if commit {
            Some(Unmerged::Commit)
        } else {
            Some(Unmerged::Ended)
        };
        let s = &mut self.stats.er1;
        match why {
            None if by_parent => s.merged_by_parent += 1,
            None => {}
            Some(Unmerged::View) => s.unmerged_view += 1,
            Some(Unmerged::Commit) => s.unmerged_commit += 1,
            Some(Unmerged::Uav) => s.unmerged_uav += 1,
            Some(Unmerged::Ended) => s.unmerged_ended += 1,
            Some(Unmerged::Clear) => s.unmerged_clear += 1,
        }
        let merge = by_parent && why.is_none();
        match why {
            Some(w) => self.tbdr.note_unmerged(w),
            None if merge => {
                self.tbdr.note_merged_by_parent();
                // its attachments may hold the previous pass's unstored writes
                self.er1.pending.merged_by_texture();
            }
            None => {}
        }
        (merge, why)
    }
}
