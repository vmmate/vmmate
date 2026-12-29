//! Apple TBDR tile-memory limits, per-sample/per-pixel color attachment cost accounting,
//! and the pure MRT failure-handling / degradation state machine.
//!
//! Pure Rust with zero Objective-C or Metal runtime calls so every limit table, cost calculation,
//! and degradation state transition is unit-tested offline.
//!
//! Design rules:
//! - Part A never pre-rejects a render pass or pipeline that Metal itself would accept (Apple7+
//!   implicit color storage limits vary between 64 B and 128 B per sample across table revisions
//!   and MSAA counts). Only `colors.len() > MAX_COLOR_ATTACHMENTS` (an unconditional ObjC
//!   out-of-bounds exception) is rejected upfront.
//! - Predictive limits here drive diagnostics/stats, lossless clear-group splitting
//!   (`passes::clear_group_len`), and post-failure MRT trimming when `VMMATE_GPU_MRT_DEGRADE=1`.

use crate::pipeline::MAX_COLOR_ATTACHMENTS;
use crate::{GpuCaps, PixelFormat};
use std::collections::{HashMap, HashSet};
use std::fmt;

/// Minimum assumed on-chip tile memory when a device reports 0 (Apple1-3 baseline).
const MIN_TILE_MEMORY_BYTES: usize = 16 * 1024;
/// Pixels per `32x32` tile (optimal TBDR binning).
const TILE_32X32_PIXELS: usize = 32 * 32;
/// Pixels per `32x16` tile (2x tile count).
const TILE_32X16_PIXELS: usize = 32 * 16;
/// Pixels per `16x16` tile (4x tile count; smallest explicit Metal tile size).
const TILE_16X16_PIXELS: usize = 16 * 16;
/// Upper bound on distinct pass signatures remembered for logging/degradation (prevents unbounded
/// memory growth under pathological dynamic target churning).
pub const MAX_TRACKED_SIGNATURES: usize = 64;

/// Runtime-derived Apple TBDR tile-memory and color-attachment advisory limits for one device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileLimits {
    /// Highest `MTLGPUFamilyAppleN` (7 = M1, 8 = M2, 9 = M3/M4, 10 = M5, 11 = M6, ...).
    pub apple_family: u32,
    /// On-chip tile memory (`MTLDevice.maxThreadgroupMemoryLength`, bytes; 32 KiB on Apple4+).
    pub tile_memory_bytes: usize,
    /// Advisory maximum total color attachment bytes per sample from Apple's Metal Feature Set
    /// Tables (32 B Apple1-3, 64 B Apple4-6, 128 B Apple7+). Used for diagnostics and post-failure
    /// trimming, never to pre-reject a pass before Metal tries it.
    pub max_color_bytes_per_sample: usize,
    /// Conservative per-sample cap for lossless coalesced clear-only passes (`clear_group_len`):
    /// capped at 64 B/sample on Apple4+ so coalesced clears never exceed even legacy 512-bit caps.
    pub clear_group_max_bytes_per_sample: usize,
    /// Conservative per-pixel cap (`bytes_per_sample * samples`) for coalesced clear-only passes:
    /// fits within a `16x16` tile in `tile_memory_bytes` (128 B/px at 32 KiB).
    pub clear_group_max_bytes_per_pixel: usize,
}

impl TileLimits {
    /// Conservative Apple7 (M1) baseline used only if an external queue reports no device.
    pub const M1_BASELINE: TileLimits = TileLimits {
        apple_family: 7,
        tile_memory_bytes: 32 * 1024,
        max_color_bytes_per_sample: 128,
        clear_group_max_bytes_per_sample: 64,
        clear_group_max_bytes_per_pixel: 128,
    };

    /// Derives tile limits from [`GpuCaps`] (M1 / Apple7 baseline, runtime-detected through M6+).
    pub fn for_caps(caps: GpuCaps) -> TileLimits {
        let tile_memory_bytes = caps.max_threadgroup_memory.max(MIN_TILE_MEMORY_BYTES);
        let max_color_bytes_per_sample = match caps.apple_family {
            0..=3 => 32,
            4..=6 => 64,
            _ => 128,
        };
        let clear_group_max_bytes_per_sample = max_color_bytes_per_sample.min(64);
        let clear_group_max_bytes_per_pixel = (tile_memory_bytes / TILE_16X16_PIXELS).max(16);
        TileLimits {
            apple_family: caps.apple_family,
            tile_memory_bytes,
            max_color_bytes_per_sample,
            clear_group_max_bytes_per_sample,
            clear_group_max_bytes_per_pixel,
        }
    }

    /// Classifies a pass's per-pixel color footprint (`bytes_per_sample * samples`) into its
    /// expected Apple TBDR tile-size tier.
    pub fn tile_tier(&self, bytes_per_pixel: usize) -> TileTier {
        let mem = self.tile_memory_bytes.max(MIN_TILE_MEMORY_BYTES);
        if bytes_per_pixel <= mem / TILE_32X32_PIXELS {
            TileTier::Tile32x32
        } else if bytes_per_pixel <= mem / TILE_32X16_PIXELS {
            TileTier::Tile32x16
        } else if bytes_per_pixel <= mem / TILE_16X16_PIXELS {
            TileTier::Tile16x16
        } else {
            TileTier::OverTile32K
        }
    }

    /// Computes color attachment storage cost for `colors` at `samples` samples per pixel.
    /// Depth/stencil attachments use separate hardware tile storage and are excluded.
    pub fn pass_color_cost(&self, colors: &[Option<PixelFormat>], samples: u32) -> PassColorCost {
        let samples = samples.max(1);
        let mut active_slots = 0u8;
        let mut bytes_per_sample = 0usize;
        for f in colors.iter().flatten() {
            if !f.is_depth() {
                active_slots = active_slots.saturating_add(1);
                bytes_per_sample = bytes_per_sample.saturating_add(f.bytes_per_pixel());
            }
        }
        let bytes_per_pixel = bytes_per_sample.saturating_mul(samples as usize);
        PassColorCost {
            active_slots,
            samples,
            bytes_per_sample,
            bytes_per_pixel,
            tier: self.tile_tier(bytes_per_pixel),
        }
    }

    /// Whether `colors` at `samples` exceeds the conservative tile-memory bound
    /// (`clear_group_max_bytes_per_sample` or `clear_group_max_bytes_per_pixel`).
    pub fn exceeds_conservative(&self, colors: &[Option<PixelFormat>], samples: u32) -> bool {
        let cost = self.pass_color_cost(colors, samples);
        cost.bytes_per_sample > self.clear_group_max_bytes_per_sample
            || cost.bytes_per_pixel > self.clear_group_max_bytes_per_pixel
    }

    /// Appends tile-budget context to a real Metal error string when `cost` exceeds advisory
    /// tile limits (never used to pre-reject; diagnostic enrichment only).
    pub fn enrich_error(&self, base: String, cost: PassColorCost) -> String {
        if cost.bytes_per_sample > self.clear_group_max_bytes_per_sample
            || cost.tier == TileTier::OverTile32K
        {
            format!(
                "{base} [tile: {cost}, Apple{} advisory {} B/sample, {} KiB tile]",
                self.apple_family,
                self.max_color_bytes_per_sample,
                self.tile_memory_bytes / 1024,
            )
        } else {
            base
        }
    }
}

/// Expected Apple TBDR hardware tile-size tier from per-pixel color attachment bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TileTier {
    /// Fits `32x32` tiles (<= 32 B/px on 32 KiB tile memory) — optimal binning.
    Tile32x32 = 0,
    /// Shrinks to `32x16` tiles (33..=64 B/px on 32 KiB) — 2x tile count.
    Tile32x16 = 1,
    /// Shrinks to `16x16` tiles (65..=128 B/px on 32 KiB) — 4x tile count.
    Tile16x16 = 2,
    /// Exceeds `16x16` in 32 KiB (> 128 B/px) — high partial-render / rejection risk.
    OverTile32K = 3,
}

impl TileTier {
    pub const COUNT: usize = 4;
}

/// Combined color attachment storage footprint of a render pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PassColorCost {
    /// Number of non-`None` colour attachments.
    pub active_slots: u8,
    /// Sample count (`>= 1`).
    pub samples: u32,
    /// Sum of `PixelFormat::bytes_per_pixel()` across active colour attachments.
    pub bytes_per_sample: usize,
    /// `bytes_per_sample * samples` (tile-memory footprint per pixel).
    pub bytes_per_pixel: usize,
    /// Expected TBDR tile-size tier for `bytes_per_pixel`.
    pub tier: TileTier,
}

impl fmt::Display for PassColorCost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} colour RTs, {} B/sample, {} B/px ({}x MSAA, {:?})",
            self.active_slots, self.bytes_per_sample, self.bytes_per_pixel, self.samples, self.tier
        )
    }
}

/// Why opening a render pass failed cleanly instead of panicking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderPassError {
    /// More than `MAX_COLOR_ATTACHMENTS` (8) colour attachment slots (ObjC bounds exception).
    TooManyColorAttachments { count: usize, max: usize },
    /// Metal's `renderCommandEncoderWithDescriptor:` returned `nil`.
    NilEncoder { cost: PassColorCost },
}

impl fmt::Display for RenderPassError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RenderPassError::TooManyColorAttachments { count, max } => {
                write!(f, "{count} colour attachments exceed Metal limit {max}")
            }
            RenderPassError::NilEncoder { cost } => {
                write!(
                    f,
                    "renderCommandEncoderWithDescriptor returned nil ({cost})"
                )
            }
        }
    }
}

impl std::error::Error for RenderPassError {}

/// Format + sample-count signature of a pass's colour attachments (for deduplicating diagnostics
/// and remembering real Metal failures under `VMMATE_GPU_MRT_DEGRADE=1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MrtPassSig {
    pub formats: [u16; MAX_COLOR_ATTACHMENTS],
    pub samples: u32,
}

impl MrtPassSig {
    pub fn of(colors: &[Option<PixelFormat>], samples: u32) -> MrtPassSig {
        let mut formats = [0u16; MAX_COLOR_ATTACHMENTS];
        for (slot, c) in formats.iter_mut().zip(colors.iter()) {
            *slot = c.map_or(0, |f| f as u16);
        }
        MrtPassSig {
            formats,
            samples: samples.max(1),
        }
    }

    /// Number of slots up to and including the last active colour attachment.
    pub fn slot_count(&self) -> usize {
        self.formats
            .iter()
            .rposition(|&f| f != 0)
            .map_or(0, |i| i + 1)
    }
}

/// Action the executor takes after a real Metal render-pass failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureAction {
    /// Leave pass failed and skip draws (`VMMATE_GPU_MRT_DEGRADE` off, or cannot trim further).
    Skip { log: bool },
    /// `VMMATE_GPU_MRT_DEGRADE=1`: trim trailing colour slots to `0..keep_len` and retry.
    RetryTrimmed { keep_len: usize, log: bool },
}

/// Pure failure-handling and post-failure MRT degradation state machine.
///
/// With `degrade == false` (default), `learned_trim` always returns `None` and `on_metal_failure`
/// always returns `FailureAction::Skip` (logging once per pass signature, up to
/// [`MAX_TRACKED_SIGNATURES`]).
///
/// With `degrade == true` (`VMMATE_GPU_MRT_DEGRADE=1`), a signature is never trimmed until Metal
/// actually fails to open it; on failure, trailing colour slots are progressively trimmed and the
/// working prefix length is cached for subsequent opens of that signature.
#[derive(Debug, Default)]
pub struct MrtDegradeState {
    degrade: bool,
    logged: HashSet<MrtPassSig>,
    trimmed: HashMap<MrtPassSig, usize>,
}

impl MrtDegradeState {
    pub fn new(degrade: bool) -> MrtDegradeState {
        MrtDegradeState {
            degrade,
            logged: HashSet::new(),
            trimmed: HashMap::new(),
        }
    }

    pub fn parse_env(v: Option<&str>) -> bool {
        matches!(v, Some("1" | "true" | "TRUE" | "yes" | "on"))
    }

    pub fn degrade_enabled(&self) -> bool {
        self.degrade
    }

    pub fn set_degrade(&mut self, on: bool) {
        self.degrade = on;
        if !on {
            self.trimmed.clear();
        }
    }

    /// Whether `sig` has previously experienced a real Metal failure (O(1) empty fast-path when
    /// no pass has ever failed).
    pub fn has_failed(&self, sig: MrtPassSig) -> bool {
        !self.logged.is_empty() && self.logged.contains(&sig)
    }

    /// Learned prefix length for `sig` after a prior real Metal failure, or `None` if `degrade`
    /// is off or `sig` has not failed.
    pub fn learned_trim(&self, sig: MrtPassSig) -> Option<usize> {
        if !self.degrade {
            return None;
        }
        self.trimmed.get(&sig).copied()
    }

    /// Decides how to react to a real Metal render-pass or pipeline failure for `sig` currently
    /// attempting `current_formats` at `samples`.
    ///
    /// Trimming under `VMMATE_GPU_MRT_DEGRADE=1` is gated on `limits.exceeds_conservative(...)`:
    /// low-footprint passes failing for non-tile reasons return `Skip` and never poison
    /// `learned_trim`.
    pub fn on_metal_failure(
        &mut self,
        sig: MrtPassSig,
        current_formats: &[Option<PixelFormat>],
        samples: u32,
        limits: TileLimits,
    ) -> FailureAction {
        let log = !self.logged.contains(&sig)
            && self.logged.len() < MAX_TRACKED_SIGNATURES
            && self.logged.insert(sig);
        if !self.degrade || !limits.exceeds_conservative(current_formats, samples) {
            self.trimmed.remove(&sig);
            return FailureAction::Skip { log };
        }
        let Some(keep_len) = next_trim_prefix(current_formats, samples, limits) else {
            self.trimmed.remove(&sig);
            return FailureAction::Skip { log };
        };
        FailureAction::RetryTrimmed { keep_len, log }
    }

    /// Records the prefix length `effective_len` that succeeded in Metal after a degraded retry.
    /// Untrimmed passes (`effective_len >= sig.slot_count()`) are never cached.
    pub fn on_metal_success(&mut self, sig: MrtPassSig, effective_len: usize) {
        if self.degrade
            && effective_len < sig.slot_count()
            && (self.trimmed.contains_key(&sig) || self.trimmed.len() < MAX_TRACKED_SIGNATURES)
        {
            self.trimmed.insert(sig, effective_len);
        }
    }
}

/// Computes the next strictly shorter colour-slot prefix after a real Metal failure on
/// `current_formats` at `samples`. Returns `None` when `<= 1` active colour slot remains.
///
/// Strategy:
/// 1. First try jumping to the longest prefix that fits within `limits.clear_group_max_bytes_*`
///    (conservative 64 B/sample & 128 B/px on Apple7+), provided it strictly drops at least one
///    trailing active slot and keeps at least one active slot.
/// 2. Otherwise (if Metal failed even below the conservative threshold, or on a subsequent retry),
///    strictly drop the last active colour slot so the loop always makes progress and terminates
///    in at most `MAX_COLOR_ATTACHMENTS - 1` steps.
pub fn next_trim_prefix(
    current_formats: &[Option<PixelFormat>],
    samples: u32,
    limits: TileLimits,
) -> Option<usize> {
    let samples = samples.max(1) as usize;
    let active_indices: Vec<(usize, usize)> = current_formats
        .iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let f = (*c)?;
            (!f.is_depth()).then_some((i, f.bytes_per_pixel()))
        })
        .collect();
    if active_indices.len() <= 1 {
        return None;
    }
    let mut sum_bps = 0usize;
    let mut fit_active = 0usize;
    let mut fit_len = 0usize;
    for &(idx, bpp) in &active_indices {
        let next_bps = sum_bps.saturating_add(bpp);
        let next_bpp = next_bps.saturating_mul(samples);
        if fit_active == 0
            || (next_bps <= limits.clear_group_max_bytes_per_sample
                && next_bpp <= limits.clear_group_max_bytes_per_pixel)
        {
            sum_bps = next_bps;
            fit_active += 1;
            fit_len = idx + 1;
        } else {
            break;
        }
    }
    if fit_active > 0 && fit_active < active_indices.len() {
        return Some(fit_len);
    }
    // Conservative fit kept everything (Metal failed below our advisory cap): drop the last
    // active slot strictly.
    let prev_idx = active_indices[active_indices.len() - 2].0;
    Some(prev_idx + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(apple_family: u32, max_tg: usize) -> GpuCaps {
        GpuCaps {
            apple_family,
            metal3: apple_family >= 7,
            metal4: apple_family >= 7,
            raytracing: apple_family >= 9,
            max_threadgroup_memory: max_tg,
            argument_buffers_tier: 2,
            unified_memory: true,
            read_write_tier2: true,
        }
    }

    #[test]
    fn family_table_m1_to_m6_and_future() {
        let a3 = TileLimits::for_caps(caps(3, 16 * 1024));
        assert_eq!(a3.tile_memory_bytes, 16 * 1024);
        assert_eq!(a3.max_color_bytes_per_sample, 32);
        assert_eq!(a3.clear_group_max_bytes_per_sample, 32);
        assert_eq!(a3.clear_group_max_bytes_per_pixel, 64);

        let a6 = TileLimits::for_caps(caps(6, 32 * 1024));
        assert_eq!(a6.max_color_bytes_per_sample, 64);
        assert_eq!(a6.clear_group_max_bytes_per_sample, 64);
        assert_eq!(a6.clear_group_max_bytes_per_pixel, 128);

        // M1 (Apple7) through M6 (Apple11) and future Apple12+:
        for fam in [7, 8, 9, 10, 11, 12] {
            let l = TileLimits::for_caps(caps(fam, 32 * 1024));
            assert_eq!(l.apple_family, fam);
            assert_eq!(l.tile_memory_bytes, 32 * 1024);
            assert_eq!(l.max_color_bytes_per_sample, 128);
            assert_eq!(l.clear_group_max_bytes_per_sample, 64);
            assert_eq!(l.clear_group_max_bytes_per_pixel, 128);
        }

        // Zero tile memory reported by an unusual device floors safely at 16 KiB.
        let z = TileLimits::for_caps(caps(7, 0));
        assert_eq!(z.tile_memory_bytes, MIN_TILE_MEMORY_BYTES);
        assert_eq!(z.clear_group_max_bytes_per_pixel, 64);
    }

    #[test]
    fn cost_and_tile_tiers() {
        let l = TileLimits::for_caps(caps(8, 32 * 1024));

        // Valley/Heaven G-buffer: 3 x Rgba8Unorm x1 = 12 B/px -> Tile32x32
        let valley = l.pass_color_cost(
            &[
                Some(PixelFormat::Rgba8Unorm),
                Some(PixelFormat::Rgba8Unorm),
                Some(PixelFormat::Rgba8Unorm),
            ],
            1,
        );
        assert_eq!(valley.active_slots, 3);
        assert_eq!(valley.bytes_per_sample, 12);
        assert_eq!(valley.bytes_per_pixel, 12);
        assert_eq!(valley.tier, TileTier::Tile32x32);

        // FFXIV G-buffer: 4 x Bgra8Unorm + 1 x Rgba16Float x1 = 24 B/px -> Tile32x32
        let ffxiv = l.pass_color_cost(
            &[
                Some(PixelFormat::Bgra8Unorm),
                Some(PixelFormat::Bgra8Unorm),
                Some(PixelFormat::Bgra8Unorm),
                Some(PixelFormat::Rgba16Float),
                Some(PixelFormat::Bgra8Unorm),
            ],
            1,
        );
        assert_eq!(ffxiv.active_slots, 5);
        assert_eq!(ffxiv.bytes_per_sample, 24);
        assert_eq!(ffxiv.bytes_per_pixel, 24);
        assert_eq!(ffxiv.tier, TileTier::Tile32x32);

        // 4 x Rgba16Float = 32 B/sample -> 32x32 @ 1x, 32x16 @ 2x, 16x16 @ 4x
        let four16 = [Some(PixelFormat::Rgba16Float); 4];
        assert_eq!(l.pass_color_cost(&four16, 1).tier, TileTier::Tile32x32);
        assert_eq!(l.pass_color_cost(&four16, 2).tier, TileTier::Tile32x16);
        assert_eq!(l.pass_color_cost(&four16, 4).tier, TileTier::Tile16x16);

        // 8 x Rgba32Float @ 4x = 128 B/sample, 512 B/px -> OverTile32K
        let eight32 = [Some(PixelFormat::Rgba32Float); 8];
        let wide = l.pass_color_cost(&eight32, 4);
        assert_eq!(wide.active_slots, 8);
        assert_eq!(wide.bytes_per_sample, 128);
        assert_eq!(wide.bytes_per_pixel, 512);
        assert_eq!(wide.tier, TileTier::OverTile32K);

        // Depth-only / attachment-less pass: 0 color bytes
        let empty = l.pass_color_cost(&[], 1);
        assert_eq!(empty.bytes_per_sample, 0);
        assert_eq!(empty.bytes_per_pixel, 0);
        assert_eq!(empty.tier, TileTier::Tile32x32);
    }

    #[test]
    fn failure_state_machine_default_off_skips_and_dedupes_log() {
        let l = TileLimits::for_caps(caps(8, 32 * 1024));
        let mut st = MrtDegradeState::new(false);
        let fmts = [Some(PixelFormat::Rgba32Float); 6];
        let sig = MrtPassSig::of(&fmts, 4);

        // Default off: never trims ahead of time, skips on failure, logs once per signature.
        assert_eq!(st.learned_trim(sig), None);
        assert_eq!(
            st.on_metal_failure(sig, &fmts, 4, l),
            FailureAction::Skip { log: true }
        );
        assert_eq!(
            st.on_metal_failure(sig, &fmts, 4, l),
            FailureAction::Skip { log: false }
        );
        assert_eq!(st.learned_trim(sig), None);
    }

    #[test]
    fn failure_state_machine_degrade_acts_only_after_real_metal_failure() {
        let l = TileLimits::for_caps(caps(8, 32 * 1024));
        let mut st = MrtDegradeState::new(true);
        let fmts = [Some(PixelFormat::Rgba32Float); 6];
        let sig = MrtPassSig::of(&fmts, 1);

        // Before any Metal failure: NEVER pre-trims even though 96 B/sample > 64 B.
        assert_eq!(st.learned_trim(sig), None);

        // First real Metal failure on 6 x RGBA32F 1x (96 B/sample > 64 B conservative cap):
        // trims trailing slots to 4 (64 B/sample), without caching until Metal accepts it.
        assert_eq!(
            st.on_metal_failure(sig, &fmts, 1, l),
            FailureAction::RetryTrimmed {
                keep_len: 4,
                log: true
            }
        );
        assert_eq!(st.learned_trim(sig), None);
        // Once Metal accepts 4 slots, future opens of `sig` jump straight to 4.
        st.on_metal_success(sig, 4);
        assert_eq!(st.learned_trim(sig), Some(4));

        // If 4 slots (64 B/sample, within conservative cap) fails later for a non-tile reason,
        // `on_metal_failure` must Skip and clear the cached trim instead of trimming further.
        assert_eq!(
            st.on_metal_failure(sig, &fmts[..4], 1, l),
            FailureAction::Skip { log: false }
        );
        assert_eq!(st.learned_trim(sig), None);

        // Low-footprint pass (2 x BGRA8 1x = 8 B/px) failing for a non-tile reason must NEVER
        // trim or populate `learned_trim`, even with `degrade == true`.
        let small = [Some(PixelFormat::Bgra8Unorm); 2];
        let sig_small = MrtPassSig::of(&small, 1);
        assert_eq!(
            st.on_metal_failure(sig_small, &small, 1, l),
            FailureAction::Skip { log: true }
        );
        assert_eq!(st.learned_trim(sig_small), None);

        // Terminates cleanly at <= 1 active slot (never loops infinitely).
        let single = [Some(PixelFormat::Rgba32Float)];
        let sig1 = MrtPassSig::of(&single, 1);
        assert_eq!(
            st.on_metal_failure(sig1, &single, 1, l),
            FailureAction::Skip { log: true }
        );

        // Sparse attachments preserve holes while trimming trailing slots.
        let sparse = [
            Some(PixelFormat::Rgba32Float),
            None,
            Some(PixelFormat::Rgba32Float),
            Some(PixelFormat::Rgba32Float),
        ];
        // At 4x MSAA (192 B/px > 128 B/px clear_group cap), 2 active slots = 128 B/px fits at len 3.
        assert_eq!(next_trim_prefix(&sparse, 4, l), Some(3));
        // If 3 still fails (2 active slots), next drops slot 2 -> len 1 (keeping slot 0).
        assert_eq!(next_trim_prefix(&sparse[..3], 4, l), Some(1));
        // At 1 active slot, cannot trim further.
        assert_eq!(next_trim_prefix(&sparse[..1], 4, l), None);
    }

    #[test]
    fn failure_state_machine_caps_tracked_signatures() {
        let l = TileLimits::for_caps(caps(8, 32 * 1024));
        let mut st = MrtDegradeState::new(false);
        let fmts = [Some(PixelFormat::Rgba32Float); 5];
        for s in 1..=(MAX_TRACKED_SIGNATURES as u32 + 10) {
            let sig = MrtPassSig {
                formats: MrtPassSig::of(&fmts, 1).formats,
                samples: s,
            };
            let act = st.on_metal_failure(sig, &fmts, 1, l);
            let expect_log = (s as usize) <= MAX_TRACKED_SIGNATURES;
            assert_eq!(act, FailureAction::Skip { log: expect_log });
        }
    }

    #[test]
    fn failure_state_machine_does_not_poison_cache_when_all_retries_fail() {
        let l = TileLimits::for_caps(caps(8, 32 * 1024));
        let mut st = MrtDegradeState::new(true);
        let fmts = [Some(PixelFormat::Rgba32Float); 6];
        let sig = MrtPassSig::of(&fmts, 1);

        // Simulate a non-MRT failure where an over-budget pass fails even after trimming into
        // conservative bounds (6 -> 4 -> Skip): must stop cleanly and leave learned_trim empty.
        let mut cur = fmts.len();
        while let FailureAction::RetryTrimmed { keep_len, .. } =
            st.on_metal_failure(sig, &fmts[..cur], 1, l)
        {
            assert!(keep_len < cur);
            assert_eq!(st.learned_trim(sig), None);
            cur = keep_len;
        }
        assert_eq!(cur, 4);
        // Exhausting to Skip must leave learned_trim clean (no poisoning of healthy future opens).
        assert_eq!(st.learned_trim(sig), None);

        // An untrimmed healthy open must also not populate learned_trim.
        st.on_metal_success(sig, fmts.len());
        assert_eq!(st.learned_trim(sig), None);
    }
}
