//! Render-pass churn (executor phase 3): keeping a pass's
//! render encoder open across work that used to end it.
//!
//! - **Upload prologue.** A texture upload with GPU work pending is a staging buffer + blit.
//!   Encoded into the batch's command buffer, the blit ends the open render encoder; the
//!   pass then resumes in a new encoder with Load actions (a tile store + load per
//!   attachment). When nothing encoded in the batch so far references the texture, the
//!   blit goes into the batch's *prologue* instead: a second command buffer committed just
//!   before the batch, so the GPU runs it first. Commands already in the batch never see
//!   the texture, so running the upload earlier is invisible to them; commands after the
//!   upload see it as before. "References" is tracked per batch, conservatively: every
//!   attachment, cleared view and vertex/pixel shader resource bound since the batch
//!   began (by parent texture), every texture uploaded into the batch itself, and any
//!   other blit or compute work (copies, resolves, compute, presents) makes the batch
//!   opaque: nothing more is hoisted until it is committed.
//! - **Pass merging.** `EndPass` keeps the encoder open. The next `BeginPass` reuses it when
//!   its attachments are the same views of the same textures and every load action is
//!   Load (or DontCare): the encoder state is reset as for a new pass, the tile memory
//!   stays. Anything else in between that needs another encoder ends it as before.
//!
//! - **Clear folding.** An out-of-pass `ClearRenderTargetView` / `ClearDepthStencilView`
//!   (the producer folds clears of bound targets itself; these are clears of views bound
//!   later) is held back until the next command that is not a clear, a create (other than
//!   a view: it may recreate the texture), a destroy or a buffer update. If that is a `BeginPass` with the
//!   cleared view as an attachment loading it, the clear becomes that attachment's load
//!   action (one encoder instead of two, and no store + load of the attachment); every
//!   other held clear is encoded first, in order; consecutive held clears of distinct
//!   textures of one size share one render encoder (FFXIV clears 2-3 views back to back).
//!
//! `VMMATE_GPU_PASSES=0` turns all off (A/B runs); a comma list (`hoist`, `merge`, `fold`,
//! `resume`: ER1's UAV splits and merge identity behind `VMMATE_GPU_RESUME`, and `tile`:
//! the tile-traffic reductions of `tbdr`) keeps only those.

use crate::Pass;
use std::collections::HashSet;
use std::hash::BuildHasherDefault;
use std::sync::Arc;
use std::sync::OnceLock;
use vmmate_gpucmd::hazard::Ranges;
use vmmate_metal::{BlitEncoder, CommandBuffer, Load, Texture};

/// Which pass-churn reductions are on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PassOpts {
    pub hoist: bool,
    pub merge: bool,
    pub fold: bool,
    /// ER1 (`resume`) may run (`VMMATE_GPU_RESUME` still decides whether it does).
    pub resume: bool,
}

impl PassOpts {
    pub(crate) fn from_env() -> PassOpts {
        static OPTS: OnceLock<PassOpts> = OnceLock::new();
        *OPTS
            .get_or_init(|| PassOpts::parse(vmmate_brand::var("VMMATE_GPU_PASSES").ok().as_deref()))
    }

    pub(crate) const ALL: PassOpts = PassOpts {
        hoist: true,
        merge: true,
        fold: true,
        resume: true,
    };

    pub(crate) fn parse(v: Option<&str>) -> PassOpts {
        match v {
            None | Some("" | "1") => PassOpts::ALL,
            Some(list) => {
                let on = |w| list.split(',').any(|x| x.trim() == w);
                PassOpts {
                    hoist: on("hoist"),
                    merge: on("merge"),
                    fold: on("fold"),
                    resume: on("resume"),
                }
            }
        }
    }
}

/// Exact clear metadata carried on a [`HeldClear`] for `VMMATE_GPU_CLEAR_ELIDE`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ClearInfo {
    pub epoch: u64,
    pub range: vmmate_gpucmd::clearelide::SubresourceRange,
    pub format: u32,
    pub val: vmmate_gpucmd::clearelide::ClearVal,
}

/// A held-back out-of-pass clear (see the module docs).
pub(crate) struct HeldClear {
    /// The view's texture (what a pass attaches) and the texture it was cut from.
    pub view: Arc<Texture>,
    pub parent: Arc<Texture>,
    pub layers: vmmate_metal::Layers,
    pub what: ClearValue,
    /// Present when `VMMATE_GPU_CLEAR_ELIDE` is on and `parent` is eligible.
    pub elide: Option<ClearInfo>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ClearValue {
    Color([f64; 4]),
    /// Depth and/or stencil (None: that aspect is kept).
    DepthStencil(Option<f64>, Option<u32>),
}

/// Folds colour clear `c` into the attachment of `pass` it clears (same view and
/// layers): a loaded attachment clears instead; one a held clear already turned into a
/// clear takes the later value; the pass's own clear supersedes it. False if the view is
/// not attached or its contents are discarded (DontCare).
pub(crate) fn fold_color(pass: &mut Pass, c: &HeldClear, rgba: [f64; 4], folded: &mut u32) -> bool {
    let Some(k) = (0..pass.count).find(|&k| {
        pass.targets[k]
            .as_ref()
            .is_some_and(|t| Arc::ptr_eq(t, &c.view))
            && pass.layers[k] == c.layers
    }) else {
        return false;
    };
    match pass.loads[k] {
        Load::Load => {
            pass.loads[k] = Load::Clear(rgba);
            *folded |= 1 << k;
            true
        }
        Load::Clear(_) => {
            if *folded & (1 << k) != 0 {
                pass.loads[k] = Load::Clear(rgba);
            }
            true
        }
        Load::DontCare => false,
    }
}

/// [`fold_color`] for a depth/stencil clear (each aspect it clears; bits 8 / 9 of
/// `folded`). A stencil value for a texture without stencil is ignored, as Metal would.
pub(crate) fn fold_depth(
    pass: &mut Pass,
    c: &HeldClear,
    (depth, stencil): (Option<f64>, Option<u32>),
    folded: &mut u32,
) -> bool {
    let attached = pass
        .depth
        .as_ref()
        .is_some_and(|t| Arc::ptr_eq(t, &c.view) && pass.depth_layers == c.layers);
    let stencil = stencil.filter(|_| c.view.format().has_stencil());
    if !attached
        || (depth.is_some() && matches!(pass.depth_load, Load::DontCare))
        || (stencil.is_some() && matches!(pass.stencil_load, Load::DontCare))
    {
        return false;
    }
    if let Some(d) = depth
        && (matches!(pass.depth_load, Load::Load) || *folded & (1 << 8) != 0)
    {
        pass.depth_load = Load::Clear(d);
        *folded |= 1 << 8;
    }
    if let Some(s) = stencil
        && (matches!(pass.stencil_load, Load::Load) || *folded & (1 << 9) != 0)
    {
        pass.stencil_load = Load::Clear(s);
        *folded |= 1 << 9;
    }
    true
}

/// Pure per-clear metadata for [`clear_group_len_entries`] so coalescing limits are
/// unit-tested without a Metal device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClearGroupEntry {
    pub parent: usize,
    pub width: u32,
    pub height: u32,
    pub samples: u32,
    pub layers: u32,
    pub is_depth: bool,
    pub color_bpp: usize,
}

/// Pure grouping rule behind [`clear_group_split_len`].
///
/// Splits colour clears reactively (after Metal rejects a coalesced clear-only pass) so each
/// sub-group fits within the device's conservative per-sample and per-pixel tile-memory caps
/// (`max_color_bps`, `max_color_bpp`), while always accepting at least one clear for progress.
/// Depth clears use separate hardware tile storage and do not consume colour budget.
pub(crate) fn clear_group_len_entries(
    entries: &[ClearGroupEntry],
    max_color_bps: usize,
    max_color_bpp: usize,
) -> usize {
    let Some(first) = entries.first() else {
        return 0;
    };
    let key = |c: &ClearGroupEntry| (c.width, c.height, c.samples, c.layers);
    let samples = first.samples.max(1) as usize;
    let (mut colors, mut depth, mut color_bps) = (0usize, 0usize, 0usize);
    let mut n = 0;
    for c in entries {
        let next_bps = color_bps.saturating_add(c.color_bpp);
        let next_bpp = next_bps.saturating_mul(samples);
        let fits = key(c) == key(first)
            && entries[..n].iter().all(|o| o.parent != c.parent)
            && if c.is_depth {
                depth == 0
            } else {
                colors < crate::pipeline::COLOR_SLOTS
                    && (colors == 0 || (next_bps <= max_color_bps && next_bpp <= max_color_bpp))
            };
        if !fits {
            break;
        }
        if c.is_depth {
            depth += 1;
        } else {
            colors += 1;
            color_bps = next_bps;
        }
        n += 1;
    }
    n
}

/// Reactive fallback split length for a multi-attachment clear group that Metal rejected:
/// returns a strict prefix (`1 <= n < group.len()`) fitting `limits`'s conservative tile budget
/// (falling back to `group.len() / 2` if `group` was already below the conservative cap).
pub(crate) fn clear_group_split_len(
    group: &[HeldClear],
    limits: vmmate_metal::TileLimits,
) -> usize {
    if group.len() <= 1 {
        return group.len();
    }
    const MAX_GROUP: usize = crate::pipeline::COLOR_SLOTS + 1;
    let len = group.len().min(MAX_GROUP);
    let mut entries = [ClearGroupEntry {
        parent: 0,
        width: 0,
        height: 0,
        samples: 1,
        layers: 1,
        is_depth: false,
        color_bpp: 0,
    }; MAX_GROUP];
    for (dst, c) in entries[..len].iter_mut().zip(group.iter()) {
        *dst = ClearGroupEntry {
            parent: key(&c.parent),
            width: c.view.width(),
            height: c.view.height(),
            samples: c.view.samples(),
            layers: c.layers.count,
            is_depth: matches!(c.what, ClearValue::DepthStencil(..)),
            color_bpp: c.view.format().bytes_per_pixel(),
        };
    }
    let n = clear_group_len_entries(
        &entries[..len],
        limits.clear_group_max_bytes_per_sample,
        limits.clear_group_max_bytes_per_pixel,
    );
    if n > 0 && n < group.len() {
        n
    } else {
        (group.len() / 2).max(1)
    }
}

/// How many of the clears at the start of `held` one render encoder can do: distinct
/// textures (their order then does not matter), the same size, sample count and layer
/// count (the render area and `renderTargetArrayLength` are shared), at most one
/// depth/stencil view and `COLOR_SLOTS` colour views. At least 1.
pub(crate) fn clear_group_len(held: &[HeldClear]) -> usize {
    let Some(first) = held.first() else {
        return 0;
    };
    let key = |c: &HeldClear| {
        (
            c.view.width(),
            c.view.height(),
            c.view.samples(),
            c.layers.count,
        )
    };
    let (mut colors, mut depth) = (0, 0);
    let mut n = 0;
    for c in held {
        let is_depth = matches!(c.what, ClearValue::DepthStencil(..));
        let fits = key(c) == key(first)
            && held[..n].iter().all(|o| !Arc::ptr_eq(&o.parent, &c.parent))
            && if is_depth {
                depth == 0
            } else {
                colors < crate::pipeline::COLOR_SLOTS
            };
        if !fits {
            break;
        }
        if is_depth {
            depth += 1;
        } else {
            colors += 1;
        }
        n += 1;
    }
    n
}

/// Texture identity: the address of the `Texture` inside its `Arc` (parents only).
pub(crate) fn key(t: &Texture) -> usize {
    std::ptr::from_ref(t) as usize
}

/// Descriptor heaps a batch tracks one by one (ER2); past it the batch is opaque.
pub(crate) const BATCH_HEAPS: usize = 8;

/// What the batch being encoded references (for the prologue decision).
#[derive(Default)]
pub(crate) struct Batch {
    /// Parent textures the batch references.
    touched: HashSet<usize, BuildHasherDefault<crate::IdHasher>>,
    /// ER2: Metal textures (`Texture::root`) it references through views, re-recorded from
    /// the open pass's bindings after a mid-pass commit (`Executor::er2_committed`).
    roots: HashSet<usize, BuildHasherDefault<crate::IdHasher>>,
    /// ER2: the heap bytes of the placed textures among them (by Metal heap).
    bytes: Ranges<usize>,
    /// It references a placement sparse texture (its tiles may map any byte of a heap).
    sparse: bool,
    /// ER2: the descriptor heaps its draws read (id and `dheap` uid), each once.
    pub heaps: Vec<(u32, u64)>,
    /// The batch has work whose resources are not tracked: nothing more may be hoisted.
    pub opaque: bool,
    /// The prologue command buffer (created on first hoisted upload).
    pub prologue: Option<CommandBuffer>,
}

impl Batch {
    pub(crate) fn touch(&mut self, t: &Texture) {
        if !self.opaque {
            self.touched.insert(key(t));
            self.touch_bytes(t);
        }
    }

    /// ER2: the batch references texture or view `t` by its Metal texture.
    pub(crate) fn touch_root(&mut self, t: &Texture) {
        if !self.opaque {
            self.roots.insert(t.root());
            self.touch_bytes(t);
        }
    }

    fn touch_bytes(&mut self, t: &Texture) {
        match t.placement() {
            Some((heap, offset, len)) => {
                self.bytes
                    .insert(heap, offset as u64, offset.saturating_add(len) as u64);
            }
            None => self.sparse |= t.is_sparse(),
        }
    }

    pub(crate) fn touched(&self, t: &Texture) -> bool {
        self.opaque || self.touched.contains(&key(t)) || self.roots.contains(&t.root())
    }

    /// ER2: whether placed texture `t`'s heap bytes may overlap those of a placed texture
    /// the batch references (sparse textures: always).
    pub(crate) fn touched_bytes(&self, t: &Texture) -> bool {
        self.opaque
            || self.sparse
            || t.placement().is_none_or(|(heap, offset, len)| {
                self.bytes
                    .overlaps(heap, offset as u64, offset.saturating_add(len) as u64)
            })
    }

    /// ER2: a draw of the batch read descriptor heaps `read` (id, uid) instead of making
    /// the batch opaque; past [`BATCH_HEAPS`] it is opaque.
    pub(crate) fn heap_draw(&mut self, read: &[(u32, u64)]) {
        if self.opaque {
            return;
        }
        for h in read {
            if self.heaps.contains(h) {
                continue;
            }
            if self.heaps.len() >= BATCH_HEAPS {
                self.opaque = true;
                return;
            }
            self.heaps.push(*h);
        }
    }

    /// The batch was committed: the next one starts clean.
    pub(crate) fn reset(&mut self) {
        self.touched.clear();
        self.roots.clear();
        self.bytes.clear();
        self.sparse = false;
        self.heaps.clear();
        self.opaque = false;
    }

    /// The prologue's compute encoder (the command buffer made on first use) and whether it
    /// was opened just now (a new encoder: its bindings and heap hazard sets start empty).
    /// Tessellation pre-passes hoisted ahead of the batch (`tess`, design 12.26).
    pub(crate) fn prologue_compute(
        &mut self,
        queue: &vmmate_metal::Queue,
        copies: &mut crate::present::LayerCopies,
        main: Option<&vmmate_metal::CommandBuffer>,
    ) -> (&mut vmmate_metal::ComputeEncoder, bool) {
        let cb = self.prologue.get_or_insert_with(|| {
            let mut cb = queue.command_buffer();
            copies.wait_pending_in(&mut cb);
            cb
        });
        // it commits first (G1: the main buffer's encoders may wait on its work)
        if let Some(m) = main {
            cb.precedes(m);
        }
        let fresh = !cb.in_compute();
        (cb.compute(), fresh)
    }

    /// The prologue's blit encoder (the command buffer is made on first use).
    /// The prologue commits before the executor's buffer, so it waits itself for the
    /// window layer copies still reading what it may write (a back buffer).
    pub(crate) fn prologue_blit(
        &mut self,
        queue: &vmmate_metal::Queue,
        copies: &mut crate::present::LayerCopies,
        main: Option<&vmmate_metal::CommandBuffer>,
    ) -> &mut BlitEncoder {
        let cb = self.prologue.get_or_insert_with(|| {
            let mut cb = queue.command_buffer();
            copies.wait_pending_in(&mut cb);
            cb
        });
        if let Some(m) = main {
            cb.precedes(m);
        }
        cb.blit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_batch_past_its_heap_cap_turns_opaque() {
        let mut b = Batch::default();
        let read: Vec<(u32, u64)> = (1..=BATCH_HEAPS as u32).map(|id| (id, 7)).collect();
        b.heap_draw(&read);
        b.heap_draw(&read[..2]);
        assert_eq!((b.heaps.len(), b.opaque), (BATCH_HEAPS, false));
        b.heap_draw(&[(1, 8)]);
        assert!(b.opaque, "a ninth heap (a new instance of heap 1)");
        b.reset();
        assert!(!b.opaque && b.heaps.is_empty());
    }

    #[test]
    fn options() {
        assert_eq!(PassOpts::parse(None), PassOpts::ALL);
        assert_eq!(PassOpts::parse(Some("1")), PassOpts::ALL);
        assert_eq!(
            PassOpts::parse(Some("0")),
            PassOpts {
                hoist: false,
                merge: false,
                fold: false,
                resume: false,
            }
        );
        assert_eq!(
            PassOpts::parse(Some("hoist,fold")),
            PassOpts {
                hoist: true,
                merge: false,
                fold: true,
                resume: false,
            }
        );
        assert!(!PassOpts::parse(Some("merge")).hoist);
        assert!(PassOpts::parse(Some("merge,resume")).resume);
    }

    #[test]
    fn clear_group_len_splits_over_budget_clears() {
        let entry = |id: usize, samples: u32, bpp: usize, is_depth: bool| ClearGroupEntry {
            parent: id,
            width: 1024,
            height: 1024,
            samples,
            layers: 1,
            is_depth,
            color_bpp: bpp,
        };
        // 6 consecutive RGBA32F clears (16 B/sample each = 96 B) split at conservative 64 B cap -> 4 + 2.
        let six_32f: Vec<_> = (1..=6).map(|id| entry(id, 1, 16, false)).collect();
        assert_eq!(clear_group_len_entries(&six_32f, 64, 128), 4);
        assert_eq!(clear_group_len_entries(&six_32f[4..], 64, 128), 2);

        // 5 consecutive 4x MSAA RGBA16F clears (8 B/sample * 4 = 32 B/px each = 160 B/px) split at 128 B/px -> 4 + 1.
        let five_msaa: Vec<_> = (1..=5).map(|id| entry(id, 4, 8, false)).collect();
        assert_eq!(clear_group_len_entries(&five_msaa, 64, 128), 4);
        assert_eq!(clear_group_len_entries(&five_msaa[4..], 64, 128), 1);

        // Depth clears do not consume color byte budget: 4 x RGBA32F + 1 depth stays 1 group (5).
        let mut four_plus_d: Vec<_> = (1..=4).map(|id| entry(id, 1, 16, false)).collect();
        four_plus_d.push(entry(5, 1, 8, true));
        assert_eq!(clear_group_len_entries(&four_plus_d, 64, 128), 5);

        // Normal FFXIV-sized clears (4 x Bgra8 + 1 x Rgba16F = 24 B/px) stay 1 group (5).
        let ffxiv = vec![
            entry(1, 1, 4, false),
            entry(2, 1, 4, false),
            entry(3, 1, 4, false),
            entry(4, 1, 8, false),
            entry(5, 1, 4, false),
        ];
        assert_eq!(clear_group_len_entries(&ffxiv, 64, 128), 5);

        // Even a single clear exceeding a tiny cap still makes progress (returns 1).
        let one_huge = vec![entry(1, 4, 16, false)];
        assert_eq!(clear_group_len_entries(&one_huge, 8, 8), 1);
    }
}
