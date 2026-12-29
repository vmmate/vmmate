//! Lazy `Depth32Float` → `Depth32FloatStencil8` promotion bookkeeping (`VMMATE_GPU_LAZY_DEPTH=1`,
//! default off).
//!
//! Apple Silicon GPUs (`Apple7`/M1 through M6) do not support `Depth24Unorm_Stencil8`, so
//! `D24_UNORM_S8_UINT`, `R24G8_TYPELESS`, `D32_FLOAT_S8X24_UINT`, and `R32G8X24_TYPELESS`
//! textures normally allocate `Depth32FloatStencil8` (4 B/px depth + 1 B/px stencil). When a
//! texture never uses stencil, the stencil plane wastes unified memory and TBDR tile traffic
//! (notably on `CC` clears, clear-only encoders, high pass counts past `dsblind::MAX_ORDINALS`,
//! and D3D9 `D24X8`/`DF24`).
//!
//! Under `VMMATE_GPU_LAZY_DEPTH=1` (conservative v1: `samples == 1`, non-placed, non-sparse,
//! non-shared, non-`n12`, no initial data, `USAGE_DEFAULT` only, and excluded from TB2 memoryless
//! stand-ins), eligible textures allocate `Depth32Float` first and track per-subresource uniform
//! stencil clear values here. On the first event that requires a real stencil plane (stencil SRV,
//! draw with stencil enabled, CPU upload, cross-format or partial copy, MSAA→1× resolve, share, or
//! `n12` activation), the executor promotes the texture in place to `Depth32FloatStencil8`, copies
//! exact depth values, initializes the stencil plane from the tracked clear values, and drops the
//! entry from this tracker.
//!
//! Pure `#![no_std]` + `alloc` module: every format-eligibility rule and state transition is
//! unit-tested on the host without a Metal device.

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

/// DXGI formats whose Metal representation is normally `Depth32FloatStencil8` and that may start
/// as `Depth32Float` under `VMMATE_GPU_LAZY_DEPTH=1`.
const DXGI_R32G8X24_TYPELESS: u32 = 19;
const DXGI_D32_FLOAT_S8X24_UINT: u32 = 20;
const DXGI_R24G8_TYPELESS: u32 = 44;
const DXGI_D24_UNORM_S8_UINT: u32 = 45;

/// Maximum subresources (`levels * slices`) tracked per lazy depth texture; textures with more
/// fall back to eager `Depth32FloatStencil8`.
pub const MAX_SUBRESOURCES: usize = 16_384;

/// Maximum simultaneously tracked lazy depth textures; beyond this cap new textures allocate
/// `Depth32FloatStencil8` eagerly so metadata stays bounded.
pub const MAX_TRACKED: usize = 2_048;

/// Switch state parsed from `VMMATE_GPU_LAZY_DEPTH`.
///
/// v1 is conservative-only (`Off` or `On`): un-upgraded lazy depth textures stay ineligible for
/// TB2 memoryless stand-ins.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Off,
    On,
}

impl Mode {
    /// Parses `VMMATE_GPU_LAZY_DEPTH` (default `Off`; `"1" | "on" | "true"` enables).
    pub fn parse(v: Option<&str>) -> Self {
        match v.map(str::trim) {
            Some("1" | "on" | "true") => Mode::On,
            _ => Mode::Off,
        }
    }

    #[inline]
    pub fn enabled(self) -> bool {
        matches!(self, Mode::On)
    }
}

/// Inputs to the pure texture-creation format decision [`should_create_lazy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CreateCriteria {
    pub dxgi_format: u32,
    pub samples: u32,
    pub levels: u32,
    pub slices: u32,
    pub has_init_data: bool,
    pub non_default_usage: bool,
    pub placed: bool,
    pub sparse: bool,
    pub n12_ready: bool,
    pub is_3d: bool,
}

/// Whether `dxgi_format` is a combined depth+stencil family format eligible for lazy `Depth32Float`.
#[inline]
pub fn is_lazy_depth_dxgi(dxgi_format: u32) -> bool {
    matches!(
        dxgi_format,
        DXGI_R32G8X24_TYPELESS
            | DXGI_D32_FLOAT_S8X24_UINT
            | DXGI_R24G8_TYPELESS
            | DXGI_D24_UNORM_S8_UINT
    )
}

/// Pure eligibility decision for creating a texture lazily as `Depth32Float` instead of
/// `Depth32FloatStencil8` (v1: `samples == 1`, 2D/2DArray/Cube, `USAGE_DEFAULT`, no init data,
/// non-placed, non-sparse, non-`n12`, bounded subresource count).
pub fn should_create_lazy(mode: Mode, c: CreateCriteria, tracked_len: usize) -> bool {
    if !mode.enabled() || tracked_len >= MAX_TRACKED {
        return false;
    }
    if !is_lazy_depth_dxgi(c.dxgi_format) {
        return false;
    }
    if c.samples != 1
        || c.is_3d
        || c.has_init_data
        || c.non_default_usage
        || c.placed
        || c.sparse
        || c.n12_ready
    {
        return false;
    }
    let Some(subresources) = c.levels.checked_mul(c.slices) else {
        return false;
    };
    subresources > 0 && (subresources as usize) <= MAX_SUBRESOURCES
}

/// Why a lazy `Depth32Float` texture was promoted to `Depth32FloatStencil8`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum UpgradeReason {
    StencilSrv = 0,
    StencilDraw = 1,
    Upload = 2,
    Copy = 3,
    Resolve = 4,
    Share = 5,
    N12 = 6,
}

impl UpgradeReason {
    pub const COUNT: usize = 7;
}

/// Cumulative counters for `VMMATE_GPU_STATS` and tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub created: u64,
    pub stencil_clears_elided: u64,
    pub upgraded: [u64; UpgradeReason::COUNT],
}

impl Stats {
    pub fn total_upgraded(&self) -> u64 {
        self.upgraded.iter().sum()
    }
}

/// Bookkeeping for one un-upgraded lazy `Depth32Float` texture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub object_id: u32,
    pub dxgi_format: u32,
    pub levels: u32,
    pub slices: u32,
    /// Per-subresource uniform stencil value (`slice * levels + level`), default `0`.
    pub stencil: Vec<u8>,
}

impl Entry {
    /// Returns the tracked uniform stencil byte for `(level, slice)`, or `0` if out of range.
    pub fn stencil_at(&self, level: u32, slice: u32) -> u8 {
        self.index(level, slice)
            .and_then(|idx| self.stencil.get(idx).copied())
            .unwrap_or(0)
    }

    fn index(&self, level: u32, slice: u32) -> Option<usize> {
        if level >= self.levels || slice >= self.slices {
            return None;
        }
        let s = usize::try_from(slice).ok()?;
        let l = usize::try_from(self.levels).ok()?;
        let m = usize::try_from(level).ok()?;
        s.checked_mul(l)?.checked_add(m)
    }
}

/// Pure tracker for un-upgraded lazy `Depth32Float` textures.
///
/// Keyed by `parent_id` (the executor's `spec_id(&Arc<Texture>)`), with a secondary `object_id ->
/// parent_id` index for resource-id commands (`CreateView`, `CopyResource`, `UpdateSubresource`,
/// `ShareTexture`, `n12_texture`). Liveness against `Arc` ABA pointer reuse is enforced by the
/// executor's `Weak<Texture>` map (`lazy_depth_live`), which calls [`Tracker::forget`] only once
/// `strong_count() == 0`.
pub struct Tracker {
    mode: Mode,
    entries: BTreeMap<u64, Entry>,
    by_id: BTreeMap<u32, u64>,
    stats: Stats,
}

impl Tracker {
    pub fn new(mode: Mode) -> Self {
        Self {
            mode,
            entries: BTreeMap::new(),
            by_id: BTreeMap::new(),
            stats: Stats::default(),
        }
    }

    #[inline]
    pub fn mode(&self) -> Mode {
        self.mode
    }

    #[inline]
    pub fn enabled(&self) -> bool {
        self.mode.enabled()
    }

    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    pub fn active_len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Evaluates [`should_create_lazy`] against this tracker's current mode and occupancy.
    #[inline]
    pub fn should_create(&self, c: CreateCriteria) -> bool {
        should_create_lazy(self.mode, c, self.entries.len())
    }

    /// Registers a newly created lazy `Depth32Float` texture.
    pub fn register(
        &mut self,
        parent_id: u64,
        object_id: u32,
        dxgi_format: u32,
        levels: u32,
        slices: u32,
    ) -> bool {
        let Some(subresources) = levels.checked_mul(slices) else {
            return false;
        };
        let n = subresources as usize;
        if n == 0 || n > MAX_SUBRESOURCES || self.entries.len() >= MAX_TRACKED {
            return false;
        }
        // Evict any stale mapping on the same parent_id or object_id before inserting.
        self.forget(parent_id);
        self.forget_object(object_id);
        self.entries.insert(
            parent_id,
            Entry {
                object_id,
                dxgi_format,
                levels,
                slices,
                stencil: vec![0u8; n],
            },
        );
        self.by_id.insert(object_id, parent_id);
        self.stats.created += 1;
        true
    }

    #[inline]
    pub fn is_lazy(&self, parent_id: u64) -> bool {
        self.entries.contains_key(&parent_id)
    }

    #[inline]
    pub fn entry(&self, parent_id: u64) -> Option<&Entry> {
        self.entries.get(&parent_id)
    }

    #[inline]
    pub fn object_id(&self, parent_id: u64) -> Option<u32> {
        self.entries.get(&parent_id).map(|e| e.object_id)
    }

    #[inline]
    pub fn parent_of_object(&self, object_id: u32) -> Option<u64> {
        self.by_id.get(&object_id).copied()
    }

    /// Records a uniform stencil clear value across `[mip_start..mip_start + mip_count)` and
    /// `[slice_start..slice_start + slice_count)`. Returns `true` if `parent_id` was tracked.
    pub fn note_stencil_clear(
        &mut self,
        parent_id: u64,
        mip_start: u32,
        mip_count: u32,
        slice_start: u32,
        slice_count: u32,
        value: u8,
    ) -> bool {
        let Some(e) = self.entries.get_mut(&parent_id) else {
            return false;
        };
        let mip_end = mip_start.saturating_add(mip_count).min(e.levels);
        let slice_end = slice_start.saturating_add(slice_count).min(e.slices);
        for slice in slice_start..slice_end {
            for mip in mip_start..mip_end {
                if let Some(idx) = e.index(mip, slice) {
                    e.stencil[idx] = value;
                }
            }
        }
        true
    }

    /// Records that a stencil-only clear on a lazy `Depth32Float` texture was satisfied purely in
    /// software without opening a Metal render encoder.
    #[inline]
    pub fn note_stencil_clear_elided(&mut self) {
        self.stats.stencil_clears_elided += 1;
    }

    /// Returns the tracked uniform stencil byte for `(level, slice)` of `parent_id`.
    pub fn stencil_for(&self, parent_id: u64, level: u32, slice: u32) -> Option<u8> {
        let e = self.entries.get(&parent_id)?;
        let idx = e.index(level, slice)?;
        e.stencil.get(idx).copied()
    }

    /// Returns `true` iff `parent_id` is tracked and every subresource in
    /// `[mip_start..mip_start + mip_count) x [slice_start..slice_start + slice_count)` already has
    /// tracked uniform stencil value `value`.
    pub fn range_uniform_eq(
        &self,
        parent_id: u64,
        mip_start: u32,
        mip_count: u32,
        slice_start: u32,
        slice_count: u32,
        value: u8,
    ) -> bool {
        let Some(e) = self.entries.get(&parent_id) else {
            return false;
        };
        let mip_end = mip_start.saturating_add(mip_count).min(e.levels);
        let slice_end = slice_start.saturating_add(slice_count).min(e.slices);
        for slice in slice_start..slice_end {
            for mip in mip_start..mip_end {
                if e.stencil_at(mip, slice) != value {
                    return false;
                }
            }
        }
        true
    }

    /// Propagates the uniform stencil byte for a whole-subresource copy between two tracked lazy
    /// depth textures. Returns `true` if both are tracked and in bounds.
    pub fn propagate_copy_subresource(
        &mut self,
        src_parent: u64,
        (src_level, src_slice): (u32, u32),
        dst_parent: u64,
        (dst_level, dst_slice): (u32, u32),
    ) -> bool {
        let Some(val) = self.stencil_for(src_parent, src_level, src_slice) else {
            return false;
        };
        self.note_stencil_clear(dst_parent, dst_level, 1, dst_slice, 1, val)
    }

    /// Propagates every subresource's uniform stencil byte for a whole-texture `CopyResource`
    /// between two tracked lazy depth textures of matching `(levels, slices)`.
    pub fn propagate_copy_all(&mut self, src_parent: u64, dst_parent: u64) -> bool {
        let Some(src) = self.entries.get(&src_parent) else {
            return false;
        };
        let (levels, slices) = (src.levels, src.slices);
        let bytes = src.stencil.clone();
        let Some(dst) = self.entries.get_mut(&dst_parent) else {
            return false;
        };
        if dst.levels != levels || dst.slices != slices || dst.stencil.len() != bytes.len() {
            return false;
        }
        dst.stencil.copy_from_slice(&bytes);
        true
    }

    /// Removes `parent_id` for promotion to `Depth32FloatStencil8` and records `reason`.
    pub fn take_for_upgrade(&mut self, parent_id: u64, reason: UpgradeReason) -> Option<Entry> {
        let entry = self.entries.remove(&parent_id)?;
        if self.by_id.get(&entry.object_id) == Some(&parent_id) {
            self.by_id.remove(&entry.object_id);
        }
        self.stats.upgraded[reason as usize] += 1;
        Some(entry)
    }

    /// Updates `parent_id` if a texture was swapped in place while remaining `Depth32Float`
    /// (defensive helper for `swap_texture` callers other than `upgrade_depth_stencil`).
    pub fn repoint_parent(&mut self, old_parent: u64, new_parent: u64) {
        if old_parent == new_parent {
            return;
        }
        if let Some(entry) = self.entries.remove(&old_parent) {
            if self.by_id.get(&entry.object_id) == Some(&old_parent) {
                self.by_id.insert(entry.object_id, new_parent);
            }
            self.entries.insert(new_parent, entry);
        }
    }

    /// Removes the `object_id -> parent_id` mapping on `Cmd::Destroy { id }` (keeping `entries`
    /// intact until `strong_count() == 0` in case views or passes still hold the `Arc<Texture>`).
    pub fn detach_object(&mut self, object_id: u32) {
        self.by_id.remove(&object_id);
    }

    /// Removes both the `object_id` mapping and any entry owned by `object_id`.
    pub fn forget_object(&mut self, object_id: u32) {
        if let Some(pid) = self.by_id.remove(&object_id) {
            self.entries.remove(&pid);
        }
    }

    /// Forgets `parent_id` once its `Arc<Texture>` has dropped (`strong_count() == 0`).
    pub fn forget(&mut self, parent_id: u64) {
        if let Some(entry) = self.entries.remove(&parent_id)
            && self.by_id.get(&entry.object_id) == Some(&parent_id)
        {
            self.by_id.remove(&entry.object_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_criteria() -> CreateCriteria {
        CreateCriteria {
            dxgi_format: DXGI_D24_UNORM_S8_UINT,
            samples: 1,
            levels: 1,
            slices: 1,
            has_init_data: false,
            non_default_usage: false,
            placed: false,
            sparse: false,
            n12_ready: false,
            is_3d: false,
        }
    }

    #[test]
    fn mode_parse_defaults_off_and_rejects_v2_memoryless() {
        assert_eq!(Mode::parse(None), Mode::Off);
        assert_eq!(Mode::parse(Some("")), Mode::Off);
        assert_eq!(Mode::parse(Some("0")), Mode::Off);
        assert_eq!(Mode::parse(Some("off")), Mode::Off);
        assert_eq!(Mode::parse(Some("false")), Mode::Off);
        // v1 conservative only: memoryless / 2 stay Off.
        assert_eq!(Mode::parse(Some("2")), Mode::Off);
        assert_eq!(Mode::parse(Some("memoryless")), Mode::Off);
        assert_eq!(Mode::parse(Some("1")), Mode::On);
        assert_eq!(Mode::parse(Some(" 1 ")), Mode::On);
        assert_eq!(Mode::parse(Some("on")), Mode::On);
        assert_eq!(Mode::parse(Some("true")), Mode::On);
    }

    #[test]
    fn format_decision_accepts_only_ds_families_and_excludes_msaa_placed_sparse_n12() {
        let c = base_criteria();
        // Off always refuses.
        assert!(!should_create_lazy(Mode::Off, c, 0));
        // Eligible combined depth+stencil DXGI formats.
        for f in [
            DXGI_R32G8X24_TYPELESS,
            DXGI_D32_FLOAT_S8X24_UINT,
            DXGI_R24G8_TYPELESS,
            DXGI_D24_UNORM_S8_UINT,
        ] {
            assert!(should_create_lazy(
                Mode::On,
                CreateCriteria {
                    dxgi_format: f,
                    ..c
                },
                0
            ));
        }
        // Depth-only / colour formats never take the lazy depth+stencil path.
        for f in [
            0,  // UNKNOWN
            39, // R32_TYPELESS
            40, // D32_FLOAT
            53, // R16_TYPELESS
            55, // D16_UNORM
            28, // R8G8B8A8_UNORM
            87, // B8G8R8A8_UNORM
        ] {
            assert!(!should_create_lazy(
                Mode::On,
                CreateCriteria {
                    dxgi_format: f,
                    ..c
                },
                0
            ));
        }
        // v1 exclusions: MSAA, 3D, init data, non-DEFAULT, placed, sparse, n12, caps.
        assert!(!should_create_lazy(
            Mode::On,
            CreateCriteria { samples: 2, ..c },
            0
        ));
        assert!(!should_create_lazy(
            Mode::On,
            CreateCriteria { samples: 4, ..c },
            0
        ));
        assert!(!should_create_lazy(
            Mode::On,
            CreateCriteria { is_3d: true, ..c },
            0
        ));
        assert!(!should_create_lazy(
            Mode::On,
            CreateCriteria {
                has_init_data: true,
                ..c
            },
            0
        ));
        assert!(!should_create_lazy(
            Mode::On,
            CreateCriteria {
                non_default_usage: true,
                ..c
            },
            0
        ));
        assert!(!should_create_lazy(
            Mode::On,
            CreateCriteria { placed: true, ..c },
            0
        ));
        assert!(!should_create_lazy(
            Mode::On,
            CreateCriteria { sparse: true, ..c },
            0
        ));
        assert!(!should_create_lazy(
            Mode::On,
            CreateCriteria {
                n12_ready: true,
                ..c
            },
            0
        ));
        assert!(!should_create_lazy(
            Mode::On,
            CreateCriteria { levels: 0, ..c },
            0
        ));
        assert!(!should_create_lazy(
            Mode::On,
            CreateCriteria {
                levels: 16,
                slices: 2048,
                ..c
            },
            0
        ));
        assert!(!should_create_lazy(Mode::On, c, MAX_TRACKED));
    }

    #[test]
    fn stencil_clear_tracking_is_per_mip_and_slice() {
        let mut tr = Tracker::new(Mode::On);
        assert!(tr.register(100, 7, DXGI_R24G8_TYPELESS, 3, 2));
        assert_eq!(tr.active_len(), 1);
        assert_eq!(tr.stats().created, 1);
        assert_eq!(tr.object_id(100), Some(7));
        assert_eq!(tr.parent_of_object(7), Some(100));

        // Initial stencil is 0 everywhere.
        for s in 0..2 {
            for m in 0..3 {
                assert_eq!(tr.stencil_for(100, m, s), Some(0));
            }
        }
        // Clear mip 1, slice 1 to 0x5a; other subresources stay 0.
        assert!(tr.note_stencil_clear(100, 1, 1, 1, 1, 0x5a));
        assert_eq!(tr.stencil_for(100, 0, 0), Some(0));
        assert_eq!(tr.stencil_for(100, 1, 0), Some(0));
        assert_eq!(tr.stencil_for(100, 1, 1), Some(0x5a));
        assert_eq!(tr.stencil_for(100, 2, 1), Some(0));
        // Clear all slices of mip 0 to 0x22.
        assert!(tr.note_stencil_clear(100, 0, 1, 0, 2, 0x22));
        assert_eq!(tr.stencil_for(100, 0, 0), Some(0x22));
        assert_eq!(tr.stencil_for(100, 0, 1), Some(0x22));
        assert_eq!(tr.stencil_for(100, 1, 1), Some(0x5a));
        // Range uniformity check (used by partial-area BeginPass stencil clears).
        assert!(tr.range_uniform_eq(100, 0, 1, 0, 2, 0x22));
        assert!(!tr.range_uniform_eq(100, 0, 1, 0, 2, 0x33));
        assert!(!tr.range_uniform_eq(100, 0, 2, 0, 2, 0x22));
        assert!(!tr.range_uniform_eq(999, 0, 1, 0, 1, 0));
    }

    #[test]
    fn cap_blocks_at_max_tracked_and_recovers_after_forget() {
        let mut tr = Tracker::new(Mode::On);
        let c = base_criteria();
        for i in 0..MAX_TRACKED {
            assert!(tr.should_create(c));
            assert!(tr.register((i as u64) + 1, (i as u32) + 1, DXGI_D24_UNORM_S8_UINT, 1, 1));
        }
        assert_eq!(tr.active_len(), MAX_TRACKED);
        assert!(!tr.should_create(c));
        // Forgetting a dead parent drops below MAX_TRACKED and re-enables lazy creation.
        tr.forget(1);
        assert_eq!(tr.active_len(), MAX_TRACKED - 1);
        assert!(tr.should_create(c));
    }

    #[test]
    fn copy_propagation_and_upgrade_bookkeeping() {
        let mut tr = Tracker::new(Mode::On);
        assert!(tr.register(10, 1, DXGI_D24_UNORM_S8_UINT, 2, 2));
        assert!(tr.register(20, 2, DXGI_D24_UNORM_S8_UINT, 2, 2));
        assert!(tr.note_stencil_clear(10, 0, 1, 0, 1, 0x33));
        assert!(tr.note_stencil_clear(10, 1, 1, 1, 1, 0x77));

        // Subresource propagation.
        assert!(tr.propagate_copy_subresource(10, (1, 1), 20, (0, 1)));
        assert_eq!(tr.stencil_for(20, 0, 1), Some(0x77));
        assert_eq!(tr.stencil_for(20, 0, 0), Some(0));

        // Whole-resource propagation.
        assert!(tr.propagate_copy_all(10, 20));
        assert_eq!(tr.stencil_for(20, 0, 0), Some(0x33));
        assert_eq!(tr.stencil_for(20, 1, 1), Some(0x77));
        assert_eq!(tr.stencil_for(20, 0, 1), Some(0));

        // Upgrade removes entry and bumps the exact reason counter.
        let entry = tr
            .take_for_upgrade(10, UpgradeReason::StencilDraw)
            .expect("entry");
        assert_eq!(entry.object_id, 1);
        assert_eq!(entry.stencil_at(0, 0), 0x33);
        assert_eq!(entry.stencil_at(1, 1), 0x77);
        assert!(!tr.is_lazy(10));
        assert_eq!(tr.parent_of_object(1), None);
        assert_eq!(tr.stats().upgraded[UpgradeReason::StencilDraw as usize], 1);
        assert_eq!(tr.stats().total_upgraded(), 1);
        // Second take is a no-op.
        assert!(tr.take_for_upgrade(10, UpgradeReason::Copy).is_none());
    }

    #[test]
    fn detach_and_forget_prevent_aba_reuse() {
        let mut tr = Tracker::new(Mode::On);
        assert!(tr.register(55, 9, DXGI_R24G8_TYPELESS, 1, 1));
        assert!(tr.note_stencil_clear(55, 0, 1, 0, 1, 0xaa));
        // Object id destroyed while a view still holds parent 55 alive.
        tr.detach_object(9);
        assert_eq!(tr.parent_of_object(9), None);
        assert!(tr.is_lazy(55));
        assert_eq!(tr.stencil_for(55, 0, 0), Some(0xaa));
        // Once strong_count drops to 0, forget clears parent 55.
        tr.forget(55);
        assert!(!tr.is_lazy(55));
        assert!(tr.is_empty());
        // Re-registering the same parent address starts fresh with stencil 0.
        assert!(tr.register(55, 12, DXGI_R24G8_TYPELESS, 1, 1));
        assert_eq!(tr.stencil_for(55, 0, 0), Some(0));
        assert_eq!(tr.object_id(55), Some(12));
    }

    #[test]
    fn repoint_parent_preserves_stencil_and_object_lookup() {
        let mut tr = Tracker::new(Mode::On);
        assert!(tr.register(100, 5, DXGI_D32_FLOAT_S8X24_UINT, 1, 1));
        assert!(tr.note_stencil_clear(100, 0, 1, 0, 1, 0x42));
        tr.repoint_parent(100, 200);
        assert!(!tr.is_lazy(100));
        assert!(tr.is_lazy(200));
        assert_eq!(tr.parent_of_object(5), Some(200));
        assert_eq!(tr.stencil_for(200, 0, 0), Some(0x42));

        // Detached parent whose object_id was reused must not clobber the newer mapping.
        tr.detach_object(5);
        assert!(tr.register(300, 5, DXGI_D24_UNORM_S8_UINT, 1, 1));
        tr.repoint_parent(200, 250);
        assert_eq!(tr.parent_of_object(5), Some(300));
        assert_eq!(tr.stencil_for(250, 0, 0), Some(0x42));
    }
}
