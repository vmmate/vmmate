//! Exact, conservative redundant-clear elision (`VMMATE_GPU_CLEAR_ELIDE=1`, default off;
//! `docs/designs/opt-tbdr.md`).
//!
//! A `ClearRenderTargetView` / `ClearDepthStencilView` whose target subresources (parent
//! texture, mip/slice/depth range, view pixel format, aspects) are provably still holding
//! the exact same bit-pattern clear value since the last clear that actually executed is a
//! no-op and can be dropped without holding, flushing, or breaking an open render encoder.
//!
//! Pure `#![no_std]` + `alloc` module: parent texture identities are opaque `u64`s chosen
//! by the caller (with `Weak<Texture>` liveness tracking in `vmmate-gpu` preventing address
//! reuse). Correctness is conservative:
//! - Clean records are created **only** when a clear actually executes and stores to backing
//!   memory (clear-only encoders). Clears folded into a render pass never create clean records.
//! - Unrecognized or future commands default to [`Action::InvalidateAll`]; only an explicit
//!   whitelist of non-writing opcodes preserves clean records.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use crate::cmd::{Cmd, Ext};

/// Maximum number of distinct parent textures tracked at once (bounds memory on long runs).
pub const MAX_PARENTS: usize = 512;
/// Maximum number of clean aspect entries per parent texture before conservative eviction.
pub const MAX_ENTRIES_PER_PARENT: usize = 16;
/// Maximum number of permanently ineligible (`pinned`) parent textures tracked before
/// failing closed (conservatively disabling elision so memory stays strictly bounded).
pub const MAX_PINNED: usize = 4096;

/// Parses `VMMATE_GPU_CLEAR_ELIDE` (default OFF).
pub fn parse_switch(v: Option<&str>) -> bool {
    matches!(v.map(str::trim), Some("1" | "on" | "true"))
}

/// Parent-relative subresource range covered by an RTV or DSV.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubresourceRange {
    pub mip_start: u32,
    pub mip_count: u32,
    pub slice_start: u32,
    pub slice_count: u32,
    pub depth_start: u32,
    pub depth_count: u32,
}

impl SubresourceRange {
    /// A single mip level and single array slice of a 2D (or 1D / MSAA) texture.
    pub const fn single_2d(mip: u32, slice: u32) -> SubresourceRange {
        SubresourceRange {
            mip_start: mip,
            mip_count: 1,
            slice_start: slice,
            slice_count: 1,
            depth_start: 0,
            depth_count: 1,
        }
    }

    /// True iff every count is non-zero and no start + count overflows `u32`.
    pub fn is_valid(&self) -> bool {
        self.mip_count > 0
            && self.slice_count > 0
            && self.depth_count > 0
            && self.mip_start.checked_add(self.mip_count).is_some()
            && self.slice_start.checked_add(self.slice_count).is_some()
            && self.depth_start.checked_add(self.depth_count).is_some()
    }

    /// True iff `self` is a superset of `other` along mip, slice, and depth axes.
    pub fn covers(&self, other: &SubresourceRange) -> bool {
        if !self.is_valid() || !other.is_valid() {
            return false;
        }
        let within = |a0: u32, an: u32, b0: u32, bn: u32| a0 <= b0 && b0 + bn <= a0 + an;
        within(
            self.mip_start,
            self.mip_count,
            other.mip_start,
            other.mip_count,
        ) && within(
            self.slice_start,
            self.slice_count,
            other.slice_start,
            other.slice_count,
        ) && within(
            self.depth_start,
            self.depth_count,
            other.depth_start,
            other.depth_count,
        )
    }

    /// True iff `self` and `other` share at least one (mip, slice, depth) coordinate.
    pub fn overlaps(&self, other: &SubresourceRange) -> bool {
        if !self.is_valid() || !other.is_valid() {
            return true; // conservative
        }
        let hit = |a0: u32, an: u32, b0: u32, bn: u32| a0 < b0 + bn && b0 < a0 + an;
        hit(
            self.mip_start,
            self.mip_count,
            other.mip_start,
            other.mip_count,
        ) && hit(
            self.slice_start,
            self.slice_count,
            other.slice_start,
            other.slice_count,
        ) && hit(
            self.depth_start,
            self.depth_count,
            other.depth_start,
            other.depth_count,
        )
    }
}

/// Bit-exact clear value for an RTV or DSV.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClearVal {
    /// IEEE-754 bit patterns of `[r, g, b, a]` (no NaN lanes).
    Color([u32; 4]),
    /// Clamped `[0.0, 1.0]` IEEE-754 depth bits (no NaN; `-0.0` distinct from `+0.0`)
    /// and/or stencil byte. At least one of `depth` or `stencil` is `Some`.
    DepthStencil {
        depth: Option<u32>,
        stencil: Option<u8>,
    },
}

impl ClearVal {
    /// Constructs a colour clear value; returns `None` if any channel is NaN.
    pub fn color(rgba: [f32; 4]) -> Option<ClearVal> {
        if rgba.iter().any(|c| c.is_nan()) {
            return None;
        }
        Some(ClearVal::Color(rgba.map(f32::to_bits)))
    }

    /// Constructs a depth/stencil clear value. Clamps depth to `[0.0, 1.0]` (preserving
    /// `-0.0` bits), rejects NaN, ignores stencil when `!has_stencil`, and returns `None`
    /// if no valid aspect is cleared.
    pub fn depth_stencil(
        depth: Option<f32>,
        stencil: Option<u8>,
        has_stencil: bool,
    ) -> Option<ClearVal> {
        let d = match depth {
            Some(v) if v.is_nan() => return None,
            Some(v) => Some(v.clamp(0.0, 1.0).to_bits()),
            None => None,
        };
        let s = if has_stencil { stencil } else { None };
        if d.is_none() && s.is_none() {
            return None;
        }
        Some(ClearVal::DepthStencil {
            depth: d,
            stencil: s,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AspectVal {
    Color([u32; 4]),
    Depth(u32),
    Stencil(u8),
}

impl AspectVal {
    fn conflicts_with(self, val: ClearVal) -> bool {
        matches!(
            (self, val),
            (AspectVal::Color(_), ClearVal::Color(_))
                | (
                    AspectVal::Depth(_),
                    ClearVal::DepthStencil { depth: Some(_), .. }
                )
                | (
                    AspectVal::Stencil(_),
                    ClearVal::DepthStencil {
                        stencil: Some(_),
                        ..
                    },
                )
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    range: SubresourceRange,
    format: u32,
    val: AspectVal,
}

/// Cumulative counters of [`Tracker`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub elided: u64,
}

/// Pure per-executor redundant-clear tracker.
pub struct Tracker {
    enabled: bool,
    epoch: u64,
    pinned_overflow: bool,
    entries: BTreeMap<u64, Vec<Entry>>,
    pinned: BTreeSet<u64>,
    stats: Stats,
}

impl Tracker {
    pub fn new(enabled: bool) -> Tracker {
        Tracker {
            enabled,
            epoch: 0,
            pinned_overflow: false,
            entries: BTreeMap::new(),
            pinned: BTreeSet::new(),
            stats: Stats::default(),
        }
    }

    #[inline]
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    #[inline]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    #[inline]
    pub fn pinned_overflow(&self) -> bool {
        self.pinned_overflow
    }

    /// Bumps the generation epoch and drops all clean entries. Any held clear whose
    /// `ClearInfo::epoch` predates this bump cannot record clean on flush.
    pub fn bump_epoch(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.entries.clear();
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        self.bump_epoch();
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    pub fn is_pinned(&self, parent: u64) -> bool {
        self.pinned.contains(&parent)
    }

    pub fn pinned_len(&self) -> usize {
        self.pinned.len()
    }

    /// True iff the tracker currently holds state (`entries` or `pinned`) for `parent`.
    pub fn is_tracked(&self, parent: u64) -> bool {
        self.entries.contains_key(&parent) || self.pinned.contains(&parent)
    }

    /// Returns true iff every aspect cleared by `val` on `(parent, range, format)` is
    /// provably already holding that exact bit pattern in GPU memory.
    pub fn is_redundant(
        &self,
        parent: u64,
        range: SubresourceRange,
        format: u32,
        val: ClearVal,
    ) -> bool {
        if !self.enabled
            || self.pinned_overflow
            || self.pinned.contains(&parent)
            || !range.is_valid()
        {
            return false;
        }
        let Some(list) = self.entries.get(&parent) else {
            return false;
        };
        let has = |want: AspectVal| {
            list.iter()
                .any(|e| e.format == format && e.range.covers(&range) && e.val == want)
        };
        match val {
            ClearVal::Color(bits) => has(AspectVal::Color(bits)),
            ClearVal::DepthStencil { depth, stencil } => {
                if depth.is_none() && stencil.is_none() {
                    return false;
                }
                depth.is_none_or(|d| has(AspectVal::Depth(d)))
                    && stencil.is_none_or(|s| has(AspectVal::Stencil(s)))
            }
        }
    }

    /// Notes that a redundant clear was dropped.
    pub fn note_elided(&mut self) {
        self.stats.elided += 1;
    }

    /// Called when a clear is queued/executed (NOT elided): drops any overlapping clean
    /// entries for the cleared aspect(s) regardless of view format so a later clear before
    /// flush cannot match an older value.
    pub fn on_clear_not_elided(&mut self, parent: u64, range: SubresourceRange, val: ClearVal) {
        let Some(list) = self.entries.get_mut(&parent) else {
            return;
        };
        list.retain(|e| !(e.val.conflicts_with(val) && e.range.overlaps(&range)));
        if list.is_empty() {
            self.entries.remove(&parent);
        }
    }

    /// Records that a clear captured at `epoch` actually executed and stored to backing
    /// memory. If `epoch` no longer matches [`Self::epoch`], invalidates `parent` instead.
    pub fn record_executed_clear_at(
        &mut self,
        epoch: u64,
        parent: u64,
        range: SubresourceRange,
        format: u32,
        val: ClearVal,
    ) {
        if epoch != self.epoch {
            self.invalidate_parent(parent);
            return;
        }
        self.record_executed_clear(parent, range, format, val);
    }

    /// Records that a clear actually executed and stored to backing memory (clear-only
    /// encoder with `MTLStoreActionStore`).
    pub fn record_executed_clear(
        &mut self,
        parent: u64,
        range: SubresourceRange,
        format: u32,
        val: ClearVal,
    ) {
        if !self.enabled {
            return;
        }
        if !range.is_valid() {
            self.invalidate_parent(parent);
            return;
        }
        if self.pinned_overflow || self.pinned.contains(&parent) {
            return;
        }
        self.on_clear_not_elided(parent, range, val);
        if !self.entries.contains_key(&parent) && self.entries.len() >= MAX_PARENTS {
            return;
        }
        let list = self.entries.entry(parent).or_default();
        let needed = match val {
            ClearVal::Color(_) => 1,
            ClearVal::DepthStencil { depth, stencil } => {
                usize::from(depth.is_some()) + usize::from(stencil.is_some())
            }
        };
        if list.len() + needed > MAX_ENTRIES_PER_PARENT {
            list.clear();
        }
        match val {
            ClearVal::Color(bits) => list.push(Entry {
                range,
                format,
                val: AspectVal::Color(bits),
            }),
            ClearVal::DepthStencil { depth, stencil } => {
                if let Some(d) = depth {
                    list.push(Entry {
                        range,
                        format,
                        val: AspectVal::Depth(d),
                    });
                }
                if let Some(s) = stencil {
                    list.push(Entry {
                        range,
                        format,
                        val: AspectVal::Stencil(s),
                    });
                }
            }
        }
    }

    /// Drops every clean entry for `parent`.
    pub fn invalidate_parent(&mut self, parent: u64) {
        self.entries.remove(&parent);
    }

    /// Drops every clean entry across all textures and bumps the epoch (keeps `pinned`
    /// ineligibility).
    pub fn invalidate_all(&mut self) {
        self.bump_epoch();
    }

    /// Permanently marks `parent` ineligible (shared, imported, CPU-visible, etc.) until
    /// [`Self::forget`] is called after its `Arc` strong count reaches 0. Once
    /// [`MAX_PINNED`] live ineligible textures are exceeded, latches `pinned_overflow`
    /// (conservatively disabling elision) so memory stays strictly bounded.
    pub fn mark_ineligible(&mut self, parent: u64) {
        self.entries.remove(&parent);
        if self.pinned_overflow || self.pinned.contains(&parent) {
            return;
        }
        if self.pinned.len() >= MAX_PINNED {
            self.pinned_overflow = true;
            self.entries.clear();
            return;
        }
        self.pinned.insert(parent);
    }

    /// Forgets a dead texture whose `Arc` has been dropped (safe for address reuse).
    pub fn forget(&mut self, parent: u64) {
        self.entries.remove(&parent);
        self.pinned.remove(&parent);
    }
}

/// Conservative effect of one gpucmd record on tracked clean-clear records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Provably does not write any tracked GPU-only texture.
    Preserve,
    /// Writes or discards the parent texture of object `id` (texture, view, or UAV).
    InvalidateObject(u32),
    /// Render pass begins: caller invalidates attached targets AFTER `flush_clears_for`.
    RenderPass,
    /// Draw inside open pass: caller invalidates pass attachments, bound pixel UAVs, and
    /// calls `invalidate_all` if any graphics descriptor heap is bound.
    Draw,
    /// Compute dispatch: caller invalidates bound compute UAVs, and calls `invalidate_all`
    /// if a compute descriptor heap is bound.
    Dispatch,
    /// Binds UAVs: caller invalidates every listed view's parent, and calls `invalidate_all`
    /// if the stage is neither Pixel nor Compute.
    BindUavs,
    /// RTV/DSV clear (handled explicitly in `clear_view`).
    ClearView,
    /// Object destroyed: caller prunes dead `Weak` entries (`strong_count == 0`).
    Destroy(u32),
    /// Texture becomes externally shared (mark parent permanently ineligible).
    MarkIneligible(u32),
    /// Biplanar IOSurface import (mark both plane textures permanently ineligible).
    MarkIneligiblePair(u32, u32),
    /// Conservative default: invalidate all clean records.
    InvalidateAll,
}

/// Whitelist classification for core [`Cmd`] opcodes.
pub fn core_action(cmd: &Cmd<'_>, is_buffer: impl Fn(u32) -> bool) -> Action {
    match *cmd {
        // Explicit non-writing whitelist
        Cmd::CreateBuffer { .. }
        | Cmd::CreateTexture2D { .. }
        | Cmd::CreateView { .. }
        | Cmd::CreateShader { .. }
        | Cmd::CreateInputLayout { .. }
        | Cmd::CreateBlendState { .. }
        | Cmd::CreateRasterizerState { .. }
        | Cmd::CreateDepthStencilState { .. }
        | Cmd::CreateSampler { .. }
        | Cmd::EndPass
        | Cmd::SetState { .. }
        | Cmd::SetDynamic { .. }
        | Cmd::SetVertexBuffers { .. }
        | Cmd::SetIndexBuffer { .. }
        | Cmd::SetConstantBuffer { .. }
        | Cmd::SetConstantBytes { .. }
        | Cmd::SetShaderResources { .. }
        | Cmd::SetSamplers { .. }
        | Cmd::SetViewports { .. }
        | Cmd::SetScissors { .. }
        | Cmd::Fence { .. } => Action::Preserve,

        Cmd::Destroy { id } => Action::Destroy(id),
        Cmd::UpdateSubresource { id, .. } => {
            if is_buffer(id) {
                Action::Preserve
            } else {
                Action::InvalidateObject(id)
            }
        }
        Cmd::BeginPass { .. } => Action::RenderPass,
        Cmd::ClearRenderTargetView { .. } | Cmd::ClearDepthStencilView { .. } => Action::ClearView,
        Cmd::Draw { .. } | Cmd::DrawIndexed { .. } => Action::Draw,
        Cmd::Present { texture, .. } => Action::InvalidateObject(texture),
    }
}

/// Whitelist classification for extended [`Ext`] opcodes.
/// Any command not explicitly proven non-writing to textures invalidates its target or all.
pub fn ext_action(cmd: &Ext<'_>) -> Action {
    match *cmd {
        // Explicit non-writing whitelist (state, buffer-only, readbacks, hints, queries)
        Ext::CreateTexture1D { .. }
        | Ext::CreateTexture3D { .. }
        | Ext::CreateUnorderedAccessView { .. }
        | Ext::SetComputeShader { .. }
        | Ext::SetGeometryShader { .. }
        | Ext::SetTessShaders { .. }
        | Ext::CreateStreamOutput { .. }
        | Ext::SetStreamOutputTargets { .. }
        | Ext::SetStreamOutputTargets12 { .. }
        | Ext::BufferMemory { .. }
        | Ext::PersistPass { .. }
        | Ext::CbSlab { .. }
        | Ext::Readback { .. }
        | Ext::ReadbackMemory { .. }
        | Ext::ReadStreamOutputStatistics { .. }
        | Ext::CopyStructureCount { .. }
        | Ext::StreamOutputQuery { .. }
        | Ext::ResolveStreamOutputQueries { .. }
        | Ext::PresentRegion { .. }
        | Ext::PrewarmPipeline { .. }
        | Ext::PrewarmCompute { .. }
        | Ext::ViewSwizzle { .. }
        | Ext::CreateHeap { .. }
        | Ext::Place { .. }
        | Ext::TilePool { .. }
        | Ext::ReserveTexture { .. }
        | Ext::ResolveHint { .. }
        | Ext::DepthBounds { .. }
        | Ext::VertexBufferSizes { .. }
        | Ext::UavCounter { .. }
        | Ext::DescriptorHeap { .. }
        | Ext::HeapWrite { .. }
        | Ext::HeapTables { .. }
        | Ext::IndirectCount { .. }
        | Ext::BufferVa { .. }
        | Ext::IndirectCall { .. }
        | Ext::IndirectCallEnd
        | Ext::ShaderReplay
        | Ext::Timestamp { .. }
        | Ext::Occlusion(_)
        | Ext::GammaRamp { .. }
        | Ext::HdrOutput { .. } => Action::Preserve,

        // Targeted per-parent texture write / discard paths
        Ext::CopyResource { dst, .. }
        | Ext::CopySubresourceRegion { dst, .. }
        | Ext::CopyBufferToTexture { dst, .. }
        | Ext::ResolveSubresource { dst, .. } => Action::InvalidateObject(dst),
        Ext::GenerateMips { view } | Ext::ClearUnorderedAccessView { view, .. } => {
            Action::InvalidateObject(view)
        }
        Ext::Discard { id } => Action::InvalidateObject(id),
        Ext::Upscale { output, .. } => Action::InvalidateObject(output),

        // UAV bind & draws / dispatches
        Ext::SetUnorderedAccessViews { .. } => Action::BindUavs,
        Ext::DrawAuto
        | Ext::DrawIndirect { .. }
        | Ext::DrawIndexedIndirect { .. }
        | Ext::DispatchMesh { .. } => Action::Draw,
        Ext::Dispatch { .. } | Ext::DispatchIndirect { .. } => Action::Dispatch,

        // External / cross-device texture sharing and IOSurface imports
        Ext::ShareTexture { id, .. } | Ext::OpenSharedTexture { id, .. } => {
            Action::MarkIneligible(id)
        }
        Ext::ImportSurface { luma, chroma, .. } => Action::MarkIneligiblePair(luma, chroma),

        // Conservative invalidate-all: sparse mappings, async compute lanes, native D3D12
        Ext::TileMappings { .. }
        | Ext::QueueLane { .. }
        | Ext::LaneSignal { .. }
        | Ext::LaneWait { .. }
        | Ext::ListClosed { .. }
        | Ext::Execute12 { .. }
        | Ext::AllocReset { .. }
        | Ext::RootSig12 { .. }
        | Ext::Pso12 { .. }
        | Ext::Va12 { .. } => Action::InvalidateAll,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::{Cmd, Ext, ShaderStage};
    use crate::wire::List;

    #[test]
    fn switch_defaults_off_and_parses() {
        assert!(!parse_switch(None));
        assert!(!parse_switch(Some("")));
        assert!(!parse_switch(Some("0")));
        assert!(!parse_switch(Some("off")));
        assert!(!parse_switch(Some("false")));
        assert!(parse_switch(Some("1")));
        assert!(parse_switch(Some(" 1 ")));
        assert!(parse_switch(Some("on")));
        assert!(parse_switch(Some("true")));
    }

    #[test]
    fn redundant_depth_clear_elides_only_after_execution() {
        let mut t = Tracker::new(true);
        let range = SubresourceRange::single_2d(0, 0);
        let val = ClearVal::depth_stencil(Some(1.0), None, false).unwrap();
        assert!(!t.is_redundant(17, range, 90, val));
        t.record_executed_clear(17, range, 90, val);
        assert!(t.is_redundant(17, range, 90, val));
        let other_val = ClearVal::depth_stencil(Some(0.5), None, false).unwrap();
        assert!(!t.is_redundant(17, range, 90, other_val));
        t.invalidate_parent(17);
        assert!(!t.is_redundant(17, range, 90, val));
    }

    #[test]
    fn disabled_tracker_never_elides() {
        let mut t = Tracker::new(false);
        let range = SubresourceRange::single_2d(0, 0);
        let val = ClearVal::color([0.0, 0.0, 0.0, 1.0]).unwrap();
        t.record_executed_clear(1, range, 70, val);
        assert!(!t.is_redundant(1, range, 70, val));
    }

    #[test]
    fn bit_exact_float_and_nan_rejection() {
        assert!(ClearVal::color([f32::NAN, 0.0, 0.0, 1.0]).is_none());
        assert!(ClearVal::depth_stencil(Some(f32::NAN), None, false).is_none());
        assert!(ClearVal::depth_stencil(None, None, true).is_none());
        assert!(ClearVal::depth_stencil(None, Some(0), false).is_none());

        let mut t = Tracker::new(true);
        let range = SubresourceRange::single_2d(0, 0);
        let pos_zero = ClearVal::color([0.0, 0.0, 0.0, 0.0]).unwrap();
        let neg_zero = ClearVal::color([-0.0, 0.0, 0.0, 0.0]).unwrap();
        assert_ne!(pos_zero, neg_zero);
        t.record_executed_clear(1, range, 125, pos_zero);
        assert!(t.is_redundant(1, range, 125, pos_zero));
        assert!(!t.is_redundant(1, range, 125, neg_zero));

        // Depth -0.0 clamp preserves -0.0 bits, distinct from +0.0.
        let d_pos = ClearVal::depth_stencil(Some(0.0), None, false).unwrap();
        let d_neg = ClearVal::depth_stencil(Some(-0.0), None, false).unwrap();
        assert_ne!(d_pos, d_neg);
    }

    #[test]
    fn depth_and_stencil_aspects_are_independent() {
        let mut t = Tracker::new(true);
        let range = SubresourceRange::single_2d(0, 0);
        let d_only = ClearVal::depth_stencil(Some(1.0), None, true).unwrap();
        let s_only = ClearVal::depth_stencil(None, Some(0), true).unwrap();
        let both = ClearVal::depth_stencil(Some(1.0), Some(0), true).unwrap();
        let s_diff = ClearVal::depth_stencil(None, Some(7), true).unwrap();

        t.record_executed_clear(9, range, 260, d_only);
        assert!(t.is_redundant(9, range, 260, d_only));
        assert!(!t.is_redundant(9, range, 260, s_only));
        assert!(!t.is_redundant(9, range, 260, both));

        // Stencil-only clear adds stencil without wiping depth.
        t.record_executed_clear(9, range, 260, s_only);
        assert!(t.is_redundant(9, range, 260, d_only));
        assert!(t.is_redundant(9, range, 260, s_only));
        assert!(t.is_redundant(9, range, 260, both));
        assert!(!t.is_redundant(9, range, 260, s_diff));
    }

    #[test]
    fn view_format_mismatch_blocks_elision_and_invalidates_prior_format() {
        let mut t = Tracker::new(true);
        let range = SubresourceRange::single_2d(0, 0);
        let val = ClearVal::color([0.5, 0.5, 0.5, 1.0]).unwrap();
        // Clear as Rgba8Unorm (70)
        t.record_executed_clear(10, range, 70, val);
        assert!(t.is_redundant(10, range, 70, val));
        // Same float value through Rgba8UnormSrgb (71) writes different bytes -> NOT redundant!
        assert!(!t.is_redundant(10, range, 71, val));
        // Queuing the sRGB clear invalidates the Unorm record even before flush.
        t.on_clear_not_elided(10, range, val);
        assert!(!t.is_redundant(10, range, 70, val));
    }

    #[test]
    fn on_clear_not_elided_prevents_stale_aba_match_before_flush() {
        let mut t = Tracker::new(true);
        let range = SubresourceRange::single_2d(0, 0);
        let v1 = ClearVal::depth_stencil(Some(1.0), None, false).unwrap();
        let v0 = ClearVal::depth_stencil(Some(0.0), None, false).unwrap();
        t.record_executed_clear(17, range, 90, v1);
        assert!(t.is_redundant(17, range, 90, v1));
        // Clear to 0.0 is queued (not elided) -> invalidates 1.0 immediately!
        t.on_clear_not_elided(17, range, v0);
        // Subsequent clear back to 1.0 before flush MUST NOT be elided!
        assert!(!t.is_redundant(17, range, 90, v1));
    }

    #[test]
    fn subresource_range_covers_and_overlaps_mips_slices_and_3d_depth() {
        let mut t = Tracker::new(true);
        let all_slices = SubresourceRange {
            mip_start: 0,
            mip_count: 1,
            slice_start: 0,
            slice_count: 6,
            depth_start: 0,
            depth_count: 1,
        };
        let slice_2 = SubresourceRange::single_2d(0, 2);
        let mip_1 = SubresourceRange::single_2d(1, 0);
        let val = ClearVal::depth_stencil(Some(1.0), None, false).unwrap();

        t.record_executed_clear(20, all_slices, 90, val);
        assert!(t.is_redundant(20, slice_2, 90, val));
        assert!(!t.is_redundant(20, mip_1, 90, val));

        // 3D depth planes: 2..4 does not cover 1..4, does cover 2..3.
        let d24 = SubresourceRange {
            mip_start: 0,
            mip_count: 1,
            slice_start: 0,
            slice_count: 1,
            depth_start: 2,
            depth_count: 2,
        };
        let d23 = SubresourceRange {
            depth_start: 2,
            depth_count: 1,
            ..d24
        };
        let d14 = SubresourceRange {
            depth_start: 1,
            depth_count: 3,
            ..d24
        };
        let c = ClearVal::color([1.0, 0.0, 0.0, 1.0]).unwrap();
        t.record_executed_clear(21, d24, 70, c);
        assert!(t.is_redundant(21, d23, 70, c));
        assert!(!t.is_redundant(21, d14, 70, c));
    }

    #[test]
    fn pinned_ineligible_and_forget_lifecycle() {
        let mut t = Tracker::new(true);
        let range = SubresourceRange::single_2d(0, 0);
        let val = ClearVal::color([0.0, 0.0, 0.0, 1.0]).unwrap();
        t.record_executed_clear(30, range, 70, val);
        assert!(t.is_redundant(30, range, 70, val));

        t.mark_ineligible(30);
        assert!(t.is_pinned(30));
        assert!(!t.is_redundant(30, range, 70, val));
        t.record_executed_clear(30, range, 70, val);
        assert!(!t.is_redundant(30, range, 70, val));

        // invalidate_all keeps pinned status.
        t.invalidate_all();
        assert!(t.is_pinned(30));

        // forget clears both entries and pinned (only called when Arc strong_count == 0).
        t.forget(30);
        assert!(!t.is_pinned(30));
        t.record_executed_clear(30, range, 70, val);
        assert!(t.is_redundant(30, range, 70, val));
    }

    #[test]
    fn caps_are_bounded_and_conservative() {
        let mut t = Tracker::new(true);
        let val = ClearVal::depth_stencil(Some(1.0), None, false).unwrap();
        for p in 0..(MAX_PARENTS as u64 + 10) {
            t.record_executed_clear(p, SubresourceRange::single_2d(0, 0), 90, val);
        }
        assert!(t.is_redundant(0, SubresourceRange::single_2d(0, 0), 90, val));
        assert!(!t.is_redundant(
            MAX_PARENTS as u64 + 5,
            SubresourceRange::single_2d(0, 0),
            90,
            val
        ));

        // Per-parent entry cap evicts conservatively without panicking.
        for slice in 0..(MAX_ENTRIES_PER_PARENT as u32 + 4) {
            t.record_executed_clear(0, SubresourceRange::single_2d(0, slice), 90, val);
        }
        assert!(t.is_redundant(
            0,
            SubresourceRange::single_2d(0, MAX_ENTRIES_PER_PARENT as u32 + 3),
            90,
            val
        ));
    }

    #[test]
    fn core_and_ext_whitelist_are_conservative() {
        assert_eq!(
            core_action(
                &Cmd::SetShaderResources {
                    stage: ShaderStage::Pixel,
                    start_slot: 0,
                    views: List::Slice(&[]),
                },
                |_| false
            ),
            Action::Preserve
        );
        assert_eq!(
            core_action(
                &Cmd::UpdateSubresource {
                    id: 7,
                    subresource: 0,
                    dst_box: None,
                    row_pitch: 0,
                    depth_pitch: 0,
                    data: crate::Data::None,
                },
                |id| id == 7
            ),
            Action::Preserve
        );
        assert_eq!(
            core_action(
                &Cmd::UpdateSubresource {
                    id: 8,
                    subresource: 0,
                    dst_box: None,
                    row_pitch: 0,
                    depth_pitch: 0,
                    data: crate::Data::None,
                },
                |_| false
            ),
            Action::InvalidateObject(8)
        );
        assert_eq!(
            core_action(
                &Cmd::Draw {
                    vertex_count: 3,
                    instance_count: 1,
                    start_vertex: 0,
                    start_instance: 0,
                },
                |_| false
            ),
            Action::Draw
        );
        assert_eq!(
            ext_action(&Ext::CopyResource { dst: 5, src: 6 }),
            Action::InvalidateObject(5)
        );
        assert_eq!(
            ext_action(&Ext::Discard { id: 9 }),
            Action::InvalidateObject(9)
        );
        assert_eq!(
            ext_action(&Ext::GenerateMips { view: 11 }),
            Action::InvalidateObject(11)
        );
        assert_eq!(
            ext_action(&Ext::ClearUnorderedAccessView {
                view: 12,
                float: true,
                values: [0; 4],
            }),
            Action::InvalidateObject(12)
        );
        assert_eq!(
            ext_action(&Ext::Dispatch { x: 1, y: 1, z: 1 }),
            Action::Dispatch
        );
        assert_eq!(
            ext_action(&Ext::ShareTexture { id: 3, key: 42 }),
            Action::MarkIneligible(3)
        );
        assert_eq!(
            ext_action(&Ext::ImportSurface {
                luma: 1,
                chroma: 2,
                format: 103,
                width: 64,
                height: 64,
                surface: 1,
            }),
            Action::MarkIneligiblePair(1, 2)
        );
        assert_eq!(
            ext_action(&Ext::QueueLane { lane: 1 }),
            Action::InvalidateAll
        );
        assert_eq!(
            ext_action(&Ext::Execute12 {
                queue: 0,
                lists: List::Slice(&[]),
            }),
            Action::InvalidateAll
        );
        assert_eq!(
            ext_action(&Ext::BufferMemory {
                buffer: 4,
                addr: 0,
                len: 0,
            }),
            Action::Preserve
        );
    }

    #[test]
    fn bump_epoch_drops_clean_and_blocks_stale_held_clear_record() {
        let mut t = Tracker::new(true);
        let range = SubresourceRange::single_2d(0, 0);
        let val = ClearVal::color([1.0, 0.0, 0.0, 1.0]).unwrap();
        let e0 = t.epoch();
        t.record_executed_clear_at(e0, 42, range, 70, val);
        assert!(t.is_redundant(42, range, 70, val));

        // Bumping epoch (swap, purge, discard, CB failure) drops clean entries and rejects
        // any HeldClear captured at the older epoch.
        t.bump_epoch();
        assert_ne!(t.epoch(), e0);
        assert!(!t.is_redundant(42, range, 70, val));
        t.record_executed_clear_at(e0, 42, range, 70, val);
        assert!(!t.is_redundant(42, range, 70, val));

        // A clear captured at the current epoch succeeds.
        let e1 = t.epoch();
        t.record_executed_clear_at(e1, 42, range, 70, val);
        assert!(t.is_redundant(42, range, 70, val));
    }

    #[test]
    fn pinned_overflow_bounds_memory_and_disables_elision_conservatively() {
        let mut t = Tracker::new(true);
        let range = SubresourceRange::single_2d(0, 0);
        let val = ClearVal::color([0.0, 1.0, 0.0, 1.0]).unwrap();
        t.record_executed_clear(999_999, range, 70, val);
        assert!(t.is_redundant(999_999, range, 70, val));

        for id in 0..=(MAX_PINNED as u64) {
            t.mark_ineligible(id);
        }
        assert!(t.pinned_overflow());
        assert_eq!(t.pinned_len(), MAX_PINNED);
        assert!(!t.is_redundant(999_999, range, 70, val));
        t.record_executed_clear(999_999, range, 70, val);
        assert!(!t.is_redundant(999_999, range, 70, val));
    }

    #[test]
    fn invalid_range_record_executed_clear_invalidates_existing_clean_entry() {
        let mut t = Tracker::new(true);
        let valid = SubresourceRange::single_2d(0, 0);
        let invalid = SubresourceRange {
            mip_start: 0,
            mip_count: 0,
            slice_start: 0,
            slice_count: 1,
            depth_start: 0,
            depth_count: 1,
        };
        let val = ClearVal::color([1.0, 0.0, 0.0, 1.0]).unwrap();
        t.record_executed_clear(77, valid, 70, val);
        assert!(t.is_redundant(77, valid, 70, val));

        // Recording a clear with an invalid range must fail closed and drop existing entries.
        t.record_executed_clear(77, invalid, 70, val);
        assert!(!t.is_redundant(77, valid, 70, val));
    }
}
