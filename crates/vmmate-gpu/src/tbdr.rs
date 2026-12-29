//! Tile-memory traffic of render passes (Apple GPUs are tile-based deferred renderers):
//! what each pass loads into tile memory at its start and stores back at its end, and the
//! exact-semantics reductions of that traffic (`VMMATE_GPU_PASSOPT`).
//!
//! - **Deferred stores.** Pass encoders (`Executor::open`) start with
//!   MTLStoreActionUnknown and are stored unless something seen before the encoder ends
//!   proves an attachment's contents dead: while the encoder lingers after its last pass
//!   (`passes`: no pass open, nothing encoded since), a command that makes the whole
//!   attachment undefined or overwrites it without reading it: an `Ext::Discard` of it
//!   (D3D11 DiscardResource/DiscardView, D3D12 DiscardResource), an out-of-pass clear of
//!   the same view (every aspect the attachment has), or the next `BeginPass` attaching the
//!   same view with a Clear or DontCare load over the whole view. Anything that reads the
//!   attachment needs another encoder (a pass with other attachments, a blit, compute, a
//!   Present) and so ends this one first; a pass merged into the encoder (same
//!   attachments) may write it again, so a merge stores everything.
//! - **Discarded loads.** An `Ext::Discard` is held like an out-of-pass clear: until the
//!   next command that could see the texture. A `BeginPass` it reaches loads the discarded
//!   attachment with DontCare instead of Load. A clear of the texture after the discard
//!   drops the discard (the clear defines the contents again).
//!
//! `VMMATE_GPU_PASSOPT=0` turns both off (A/B), `verify` also runs the `check` shadow
//! executor (no reductions) and compares every Present byte for byte. They are also the
//! `tile` member of `VMMATE_GPU_PASSES` (`0`, or a list without `tile`, turns them off).
//!
//! - **Speculative stores and memoryless transients** (block TB2, `VMMATE_TBDR_SPEC`, default
//!   `exact`, i.e. speculation off; docs/designs/tbdr-speculative.md). Speculation is off by
//!   default because history-based DontCare stores and memoryless stand-ins lose contents for
//!   good when a texture is overwritten unread for several frames and then drawn once and read
//!   in later frames. When opted in (`stores` or `1`), the policy (`vmmate_gpucmd::tbdrspec`)
//!   learns, per attachment and per store of it within a frame, whether the next use of the
//!   stored contents was an overwrite or a read, from the command stream in D3D order. A store
//!   whose next use was an overwrite in the last frames gets a DontCare store when its encoder
//!   opens. A read of the texture while that encoder still lingers turns it back into a store
//!   (no cost); a read after it ended is a miss: logged once, and that texture never
//!   speculates again. Presented, CPU-read, shared, placed, reserved, imported and
//!   descriptor-heap textures never speculate. `=1` also gives transient depth and
//!   multisampled textures (never read, every pass clears them) memoryless stand-ins and
//!   makes their own storage purgeable; any other use makes it resident again first.
//!   `log` changes nothing and only counts (G-TILE's dead-store share), `stores` leaves out
//!   memoryless. In every mode except `0`, D3D12 placed textures get pixel-format views only
//!   when their format needs them (TYPELESS, depth/stencil), keeping lossless compression
//!   without any guess.
//!
//! - **KEEP** (block TBDR-PIXEL, `VMMATE_TBDR_KEEP`, default on; docs/designs/tbdr-pixel.md).
//!   An attachment loaded with Load that no draw of its encoder could write (read-only
//!   depth in lighting passes, a colour target bound with a zero write mask) ends with
//!   [`Store::IfWritten`]: vmmate-metal tracks what the draws' pipelines and depth/stencil
//!   states can write and makes it DontCare when nothing could. Only after
//!   `selftest::keep` proved on this device that such an attachment keeps every byte.
//! - **BLIND** (`VMMATE_TBDR_BLIND`, default on; `vmmate_gpucmd::dsblind`). Depth and stencil
//!   aspects loaded with Load that no draw of the pass is predicted to touch are loaded and
//!   stored DontCare (the D24S8 stencil plane, depth kept bound by post passes). A draw that
//!   touches one ends the encoder first and the pass reopens with Load: exact. Gated on the
//!   same self-test as KEEP (it covers a DontCare-loaded, DontCare-stored depth/stencil).
//! - **SINK** (`VMMATE_CLEAR_SINK_UPD`, default on): held clears sink past texture uploads
//!   into other textures.
//! - `VMMATE_TBDR_ORACLE=loads|stores|both` (vmmate-metal, a measurement that corrupts
//!   frames): drops every load or store of the game's passes, bounding what any reduction
//!   here can gain in GPU time.
//!
//! `VMMATE_GPU_STATS=<seconds>` (or `VMMATE_D3D_PROFILE`; 1 = every 2 s) prints per-frame averages to stderr:
//! passes, render encoders, attachment loads / clears / DontCare loads, stores and DontCare
//! stores, with the bytes moved between tile memory and the texture (estimated from the
//! render area, format and sample count; Metal's lossless compression makes the real
//! traffic smaller). With `VMMATE_TBDR_SPEC` on, a second `tbdr spec` line adds the
//! speculation counters per frame: stores avoided and bytes saved, hits, misses, revived;
//! real stores whose next use was an overwrite (dead stores, the G-TILE numerator); transient
//! textures and memoryless attachments.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use vmmate_gpucmd::clearelide;
use vmmate_gpucmd::dsblind;
use vmmate_gpucmd::lazydepth;
use vmmate_gpucmd::passgraph::{self, Att as PgAtt, Barrier, Graph, LoadKind};
use vmmate_gpucmd::tbdrspec::{self, Key, Policy};
use vmmate_metal::{Attachment, Layers, Load, Purgeable, RenderEncoder, Store, Texture};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Off,
    On,
    /// On, and the `check` shadow compares every Present.
    Verify,
}

impl Mode {
    pub(crate) fn parse(v: Option<&str>) -> Mode {
        match v.map(str::trim) {
            Some("0" | "off") => Mode::Off,
            Some("verify") => Mode::Verify,
            _ => Mode::On,
        }
    }

    /// `VMMATE_GPU_PASSOPT`; off as well when `VMMATE_GPU_PASSES` turns the pass
    /// reductions off (`0`) or lists them without `tile`.
    pub(crate) fn from_env() -> Mode {
        let passes = vmmate_brand::var("VMMATE_GPU_PASSES").ok();
        let listed = match passes.as_deref().map(str::trim) {
            None | Some("" | "1") => true,
            Some(list) => list.split(',').any(|w| w.trim() == "tile"),
        };
        match Mode::parse(vmmate_brand::var("VMMATE_GPU_PASSOPT").ok().as_deref()) {
            _ if !listed => Mode::Off,
            m => m,
        }
    }
}

/// One attachment of the open (deferred) pass encoder.
struct Att {
    view: Arc<Texture>,
    /// The texture the view was cut from.
    parent: Arc<Texture>,
    layers: Layers,
    bytes: u64,
    /// Its store was made DontCare.
    dead: bool,
    /// The speculation policy's key for it.
    key: Key,
    /// Its DontCare store is a prediction (`tbdrspec`), not an exact reduction.
    spec: bool,
    /// A memoryless stand-in is attached instead of `view` (never stored).
    memoryless: bool,
    /// Its load action.
    load: Load<()>,
    /// KEEP (`VMMATE_TBDR_KEEP`): loaded and kept; its store is [`Store::IfWritten`] unless
    /// it is dead.
    keep: bool,
    /// BLIND (`VMMATE_TBDR_BLIND`): a depth or stencil aspect loaded and stored DontCare
    /// because no draw of the pass is predicted to touch it (its memory is never written by
    /// this encoder: no store may ever be restored).
    blind: bool,
}

/// The attachments of the render encoder `Executor::open` opened last.
#[derive(Default)]
struct OpenEnc {
    colors: Vec<(usize, Att)>,
    /// Colour slots resolved at the end: into a scratch texture, or (hinted) straight
    /// into the app's resolve target.
    resolvable: Vec<PendingResolve>,
    depth: Option<Att>,
    stencil: Option<Att>,
    /// The Metal encoder's identity ([`RenderEncoder::identity`]) once it is open: a
    /// predicted store is turned back into a store only on that encoder.
    enc_id: Option<u64>,
    /// BLIND aspects of this encoder (`dsblind` bits).
    blind: u8,
}

impl OpenEnc {
    fn atts_mut(&mut self) -> impl Iterator<Item = (Attachment, &mut Att)> {
        self.colors
            .iter_mut()
            .map(|(i, a)| (Attachment::Color(*i), a))
            .chain(self.depth.as_mut().map(|a| (Attachment::Depth, a)))
            .chain(self.stencil.as_mut().map(|a| (Attachment::Stencil, a)))
    }
}

/// A colour attachment the pass resolves as it ends ([`Tbdr::pending_resolves`]).
#[derive(Clone)]
pub(crate) struct PendingResolve {
    pub slot: usize,
    /// Single-sampled, same format and size as the attachment (at `level`).
    pub target: Arc<Texture>,
    pub level: u32,
    pub slice: u32,
    /// `target` is the app's `ResolveSubresource` destination (`Ext::ResolveHint`), not a
    /// scratch texture: the resolve needs no copy.
    pub direct: bool,
    /// A shader resource view of `target` was bound in the pass (direct only): resolving
    /// into it while the pass's tiles may still sample it would race, so it is not done.
    pub sampled: bool,
}

/// A validated `Ext::ResolveHint` for the pass that just began.
pub(crate) struct PassHint {
    pub src: Arc<Texture>,
    pub dst: Arc<Texture>,
    pub level: u32,
    pub slice: u32,
}

/// A held `Ext::Discard`: every subresource of `parent`, or just `view` (its layers).
pub(crate) struct Discarded {
    pub parent: Arc<Texture>,
    pub view: Option<(Arc<Texture>, Layers)>,
}

impl Discarded {
    pub(crate) fn covers(
        &self,
        view: &Arc<Texture>,
        parent: &Arc<Texture>,
        layers: Layers,
    ) -> bool {
        match &self.view {
            None => Arc::ptr_eq(&self.parent, parent),
            Some((v, l)) => Arc::ptr_eq(v, view) && *l == layers,
        }
    }
}

/// Why an open (active or lingering) Metal render encoder was ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum BreakCause {
    /// BeginPass with different attachments, sample count, or incompatible views.
    Targets = 0,
    /// BeginPass on the same attachments with a Clear load action.
    ClearLoad = 1,
    /// Out-of-pass clear-only encoder (held clear flushed or unfolded).
    ClearOnly = 2,
    /// Texture/buffer UpdateSubresource or pinned BufferMemory upload blit (not hoisted).
    UploadBlit = 3,
    /// CopyResource / CopySubresourceRegion / CopyBufferToTexture / GenerateMips / upgrade_texture blit.
    CopyBlit = 4,
    /// Compute dispatch (Dispatch*, tess pre-pass, indirect/mesh clamp, UAV clear compute).
    Compute = 5,
    /// Command buffer commit (drain end, Fence, CB cap/budget, sync, readback).
    Commit = 6,
    /// Standalone or in-pass MSAA/depth resolve.
    Resolve = 7,
    /// Query (occlusion copy/sum, SO query/snapshot, timestamp).
    Query = 8,
    /// Present / frame boundary (present copy/convert/in-CB drawable/frame dump).
    Present = 9,
    /// K2 BLIND misprediction (draw touched blind depth/stencil aspect).
    BlindSplit = 10,
    /// Attachment-less pass viewport outgrew descriptor size.
    EmptyGrow = 11,
    /// Pixel-shader UAV write ordering split (mid-pass or EndPass refuse-linger).
    UavSplit = 12,
    /// Explicit EndPass without merge (merge off, dump mode), lanes, upscale, or other.
    Other = 13,
}

impl BreakCause {
    pub(crate) const COUNT: usize = 14;
    const NAMES: [&'static str; Self::COUNT] = [
        "targets",
        "clear_load",
        "clear_only",
        "upload",
        "copy",
        "compute",
        "commit",
        "resolve",
        "query",
        "present",
        "blind",
        "empty_grow",
        "uav",
        "other",
    ];
}

/// Opcode class that forced held clears into clear-only encoder(s).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum FlushClass {
    /// SetShaderResources (0x28).
    Srv = 0,
    /// UpdateSubresource (0x0b).
    Upload = 1,
    /// Copy* / Resolve* / GenerateMips / Readback (0x50..0x56, 0x58).
    Transfer = 2,
    /// SetUAVs / Dispatch* / ClearUAV (0x2d, 0x44..0x46).
    Compute = 3,
    /// BeginPass `flush_clears_for` (attached target whose clear could not fold).
    Pass = 4,
    /// CreateView (0x03) / BufferMemory (0x0f) / other resource op.
    Resource = 5,
    /// Present (0x60) / Fence (0x61).
    Frame = 6,
    /// Unfolded (`passopt.fold` off) or other opcode.
    Other = 7,
}

impl FlushClass {
    pub(crate) const COUNT: usize = 8;
    const NAMES: [&'static str; Self::COUNT] = [
        "srv", "upload", "transfer", "compute", "pass", "resource", "frame", "other",
    ];

    pub(crate) fn of_op(op: u16) -> FlushClass {
        use vmmate_gpucmd::cmd::op as o;
        match op {
            o::SET_SHADER_RESOURCES => FlushClass::Srv,
            o::UPDATE_SUBRESOURCE => FlushClass::Upload,
            o::COPY_RESOURCE
            | o::COPY_SUBRESOURCE_REGION
            | o::RESOLVE_SUBRESOURCE
            | o::GENERATE_MIPS
            | o::READBACK
            | o::COPY_STRUCTURE_COUNT
            | o::READBACK_MEMORY
            | o::COPY_BUFFER_TO_TEXTURE => FlushClass::Transfer,
            o::SET_UAVS | o::DISPATCH | o::DISPATCH_INDIRECT | o::CLEAR_UAV => FlushClass::Compute,
            o::BEGIN_PASS => FlushClass::Pass,
            o::CREATE_VIEW | o::BUFFER_MEMORY | o::CREATE_UAV => FlushClass::Resource,
            o::PRESENT | o::FENCE => FlushClass::Frame,
            _ => FlushClass::Other,
        }
    }
}

/// Per-cause render-encoder break and mid-pass reopen counters (stored inside `Report`).
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BreakStats {
    pub breaks: [u64; BreakCause::COUNT],
    pub reopens: [u64; BreakCause::COUNT],
    pub clear_flush: [u64; FlushClass::COUNT],
}

impl BreakStats {
    pub(crate) fn record(&mut self, cause: BreakCause) {
        self.breaks[cause as usize] += 1;
    }

    pub(crate) fn record_clear(&mut self, class: FlushClass) {
        self.breaks[BreakCause::ClearOnly as usize] += 1;
        self.clear_flush[class as usize] += 1;
    }

    pub(crate) fn record_reopen(&mut self, cause: BreakCause) {
        self.reopens[cause as usize] += 1;
    }

    pub(crate) fn total_breaks(&self) -> u64 {
        self.breaks.iter().sum()
    }

    pub(crate) fn total_reopens(&self) -> u64 {
        self.reopens.iter().sum()
    }

    pub(crate) fn format_line(&self, frames: u64) -> String {
        use std::fmt::Write;
        let f = frames.max(1) as f64;
        let pf = |n: u64| n as f64 / f;
        let mut out = format!(
            "vmmate-gpu tbdr breaks: per frame total {:.1} (reopens {:.1}) |",
            pf(self.total_breaks()),
            pf(self.total_reopens()),
        );
        for (i, name) in BreakCause::NAMES.iter().enumerate() {
            let _ = write!(out, " {name} {:.1}", pf(self.breaks[i]));
            if i == BreakCause::ClearOnly as usize && self.clear_flush.iter().any(|&v| v > 0) {
                let mut first = true;
                out.push_str(" (");
                for (j, fname) in FlushClass::NAMES.iter().enumerate() {
                    if self.clear_flush[j] > 0 {
                        if !first {
                            out.push_str(", ");
                        }
                        let _ = write!(out, "{fname} {:.1}", pf(self.clear_flush[j]));
                        first = false;
                    }
                }
                out.push(')');
            }
        }
        if self.total_reopens() > 0 {
            out.push_str("; reopens by cause: ");
            let mut first = true;
            for (i, name) in BreakCause::NAMES.iter().enumerate() {
                if self.reopens[i] > 0 {
                    if !first {
                        out.push_str(", ");
                    }
                    let _ = write!(out, "{name} {:.1}", pf(self.reopens[i]));
                    first = false;
                }
            }
        }
        out
    }
}

/// One line of the traced frame (`Report::trace`): either an actual Metal render encoder or
/// an annotation (`ops ...`, `held clears flushed by ...`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TraceLine {
    pub encoder: bool,
    pub text: String,
}

impl TraceLine {
    pub(crate) fn encoder(text: String) -> TraceLine {
        TraceLine {
            encoder: true,
            text,
        }
    }

    pub(crate) fn note(text: String) -> TraceLine {
        TraceLine {
            encoder: false,
            text,
        }
    }
}

pub(crate) fn count_trace_encoders(trace: &[TraceLine]) -> usize {
    trace.iter().filter(|l| l.encoder).count()
}

/// Per-frame traffic counters (`VMMATE_GPU_STATS`).
#[derive(Default, Clone, Copy)]
struct Traffic {
    frames: u64,
    passes: u64,
    encoders: u64,
    merged: u64,
    loads: u64,
    load_bytes: u64,
    clears: u64,
    dontcare_loads: u64,
    stores: u64,
    store_bytes: u64,
    dontcare_stores: u64,
    saved_store_bytes: u64,
    /// KEEP: loaded attachments no draw wrote, stored DontCare (`vmmate_metal::take_kept`).
    kept_stores: u64,
    kept_bytes: u64,
    /// BLIND: aspects opened blind (a load and a store each avoided) and their bytes (one way).
    blind_aspects: u64,
    blind_bytes: u64,
    /// Encoders ended early because a draw touched a blind aspect.
    blind_splits: u64,
    discards: u64,
    discard_loads: u64,
    /// ResolveSubresources done by the pass that rendered the source (no load of it).
    inpass_resolves: u64,
    saved_load_bytes: u64,
    /// Out-of-pass clear encoders (each: a clear load and a store per view).
    clear_encoders: u64,
    /// ER1 (`resume`): draws after UAV writes that kept or split the encoder (conflict,
    /// opaque), passes merged by texture, passes on the previous pass's textures that did not
    /// merge by `resume::Unmerged` (other views, commit, uav, ended, clear).
    er1_kept: u64,
    er1_conflict: u64,
    er1_opaque: u64,
    er1_by_parent: u64,
    er1_unmerged: [u64; 5],
    /// ER2 (`hazard`), by `hazard::Event`: placed uploads hoisted, uploads hoisted
    /// after heap draws, uploads refused for overlapping bytes or a heap naming them,
    /// tessellated pre-passes split for reading their pass's attachment, commits inside a
    /// pass.
    er2: [u64; 6],
    /// Per-cause render-encoder breaks and mid-pass reopens.
    breaks: BreakStats,
    /// Redundant clears elided (`VMMATE_GPU_CLEAR_ELIDE=1`).
    elided_clears: u64,
    /// Tile-pressure tier counts and over-budget failure/degradation totals.
    tile: TileStats,
    /// Per-window G-COVER coverage-proved `Load -> DontCare` counters (`VMMATE_TBDR_COVER`).
    cover: crate::cover::CoverStats,
}

#[derive(Default, Clone, Copy)]
struct TileStats {
    tiers: [u64; vmmate_metal::TileTier::COUNT],
    max_bps: u16,
    max_bpp: u16,
    rejected: u64,
    degraded: u64,
    worker_failed: u64,
}

struct Report {
    period: Duration,
    since: Instant,
    t: Traffic,
    /// The encoders and annotations of the frame after each report (printed at its Present).
    trace: Option<Vec<TraceLine>>,
    /// The traced frame's attachment textures (parent addresses), numbered in order of first
    /// use (`#n` on the trace lines).
    ids: Vec<usize>,
    /// The pass graph (PG1, `vmmate_gpucmd::passgraph`): what reordering passes could merge.
    graph: Graph,
    /// Whether a render pass encoder is currently open and has not yet had its break counted.
    enc_live: bool,
    /// Cause of the most recent mid-pass break (`self.pass.is_some()`), attributed to the
    /// next `open_pass()` reopen.
    last_midpass_break: Option<BreakCause>,
}

pub(crate) struct Tbdr {
    pub mode: Mode,
    open: Option<OpenEnc>,
    pub held_discards: Vec<Discarded>,
    /// The resolve textures the next deferred encoder gets (`Executor::open`).
    pub pending_resolves: Vec<PendingResolve>,
    /// The latest `Ext::ResolveHint` (src, dst, dst subresource), taken by the next
    /// `BeginPass` ([`Executor::take_resolve_hint`]) and void at any ResolveSubresource.
    pub hint: Option<(u32, u32, u32)>,
    /// That hint, validated, for the pass that took it (its encoder resolves `src`
    /// straight into `dst`, [`Executor::plan_resolves`]).
    pub pass_hint: Option<PassHint>,
    /// Multisampled textures recently resolved (ResolveSubresource sources), each with
    /// its scratch texture: a pass that attaches one also resolves it into the scratch
    /// (Metal fixes the resolve texture when the pass begins; the app's target is only
    /// known at its ResolveSubresource, which then copies the scratch).
    resolve_hist: Vec<ResolveHist>,
    /// A held clear was made while a pass was open (its draws may read the cleared
    /// texture through bindings made before): the held clears may not sink past draws.
    pub clears_pinned: bool,
    /// The textures (parents) and view aspect masks behind the compute stage's bound shader
    /// resources and UAVs, by slot (compute bindings persist across passes): a held clear may
    /// sink past a dispatch that binds none of its textures.
    cs_srvs: Vec<Option<(Arc<Texture>, u8)>>,
    cs_uavs: Vec<Option<(Arc<Texture>, u8)>>,
    /// The textures (parents) behind the pixel stage's bound UAVs, by slot: a pass never
    /// resolves straight into one (its draws read or write it while tiles resolve).
    pub(crate) ps_uavs: Vec<Option<Arc<Texture>>>,
    report: Option<Box<Report>>,
    /// Why the next pass encoder opens instead of continuing the previous pass's on the same
    /// textures (ER1, for its trace line).
    reopen_why: Option<crate::resume::Unmerged>,
    /// The speculation policy (`VMMATE_TBDR_SPEC`).
    pub spec: Policy,
    /// The textures the policy knows, by id ([`spec_id`]): an id whose texture is gone was
    /// reused by another texture.
    spec_live: HashMap<u64, Weak<Texture>>,
    /// Memoryless stand-ins by (format, size, samples, attachment slot).
    standins: Vec<(StandinKey, Arc<Texture>)>,
    /// Counters taken from the policy since the last report.
    spec_t: tbdrspec::Stats,
    /// Textures that became transient at the last frame ([`Executor::spec_frame`]).
    spec_newly: Vec<u64>,
    /// A command's uses ([`Executor::spec_pre`]), kept so a command allocates nothing.
    spec_uses: Vec<tbdrspec::Use>,
    /// An encoder's attachments and decisions ([`Executor::spec_attach`]), reused to avoid
    /// allocating per encoder.
    spec_atts: Vec<Attach>,
    spec_decs: Vec<tbdrspec::Decision>,
    /// Compute-bound tracked textures for [`Executor::spec_pre_ext`] (`Dispatch*`), reused
    /// and cleared after each dispatch so no texture reference is retained.
    spec_bound: Vec<(Arc<Texture>, u8)>,
    /// `VMMATE_TBDR_ASPECT=1` (default off): two-phase attach and aspect-aware loads/reads.
    spec_aspect: bool,
    /// Transient textures made purgeable once the GPU passed this serial (the frames that
    /// still wrote them).
    purge: Vec<(u64, u64)>,
    /// The census's pass shapes by signature (`VMMATE_GPU_STATS` with the policy observing):
    /// render area, then each attachment's format, samples and load action.
    census_shapes: HashMap<u64, String>,
    /// BLIND's policy (`VMMATE_TBDR_BLIND`, `vmmate_gpucmd::dsblind`).
    pub blind: dsblind::Policy,
    /// The aspects the current D3D pass may still open blind (predicted at its BeginPass,
    /// minus every aspect a draw of it touched).
    pub blind_pass: u8,
    /// KEEP is switched on (`VMMATE_TBDR_KEEP`, default on); it applies once
    /// `selftest::keep_ready` says this device keeps a loaded, unwritten DontCare attachment.
    pub keep: bool,
    /// Native D3D12 lists are active (`Executor::spec_stop_n12`): TB2 speculation is off.
    spec_n12_off: bool,
    /// Exact redundant-clear elision tracker (`VMMATE_GPU_CLEAR_ELIDE=1`, default off).
    pub clear_elide: clearelide::Tracker,
    /// Live `Weak<Texture>` handles for every parent in `clear_elide` (both `entries` and
    /// `pinned`): prevents `Arc` address reuse until `strong_count == 0`.
    clear_live: HashMap<u64, Weak<Texture>>,
    /// Coverage-proven `Load -> DontCare` mode (`VMMATE_TBDR_COVER=0|log|1`, default off).
    cover_mode: crate::cover::CoverMode,
    /// Cumulative G-COVER stats across the executor's lifetime (for tests and inspection).
    cover_stats: crate::cover::CoverStats,
    /// Deferred `SetShaderResources` pass-graph events queued while a lazy G-COVER pass
    /// awaits its first draw (`open_pass` replays them into `passgraph`).
    pending_pg_srvs: Vec<(u8, u32, Option<u64>)>,
    /// Deferred `pg_opaque()` from whitelisted pixel-stage `SetUnorderedAccessViews` while
    /// a lazy G-COVER pass awaits its first draw (RP2 M3).
    pending_pg_opaque: bool,
    /// Lazy `Depth32Float` → `Depth32FloatStencil8` tracker (`VMMATE_GPU_LAZY_DEPTH=1`,
    /// default off).
    pub lazy_depth: lazydepth::Tracker,
    /// Live `Weak<Texture>` handles for every un-upgraded parent in `lazy_depth`: prevents
    /// `Arc` address reuse until `strong_count == 0`.
    lazy_depth_live: HashMap<u64, Weak<Texture>>,
}

/// `VMMATE_CLEAR_SINK_UPD` (default on; `0` off): held clears sink past texture uploads into
/// other textures ([`Executor::clears_may_pass`]).
fn sink_updates() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        !matches!(
            std::env::var("VMMATE_CLEAR_SINK_UPD")
                .ok()
                .as_deref()
                .map(str::trim),
            Some("0" | "off")
        )
    })
}

/// Restores the store of attachment `a` on `e` after a reduction was undone: a kept (KEEP)
/// attachment stores only if a draw wrote it.
fn restore(e: &mut RenderEncoder, which: Attachment, a: &Att) {
    if a.keep {
        e.set_store_if_written(which, a.bytes);
    } else {
        e.set_store(which, Store::Store);
    }
}

type StandinKey = (vmmate_metal::PixelFormat, u32, u32, u32, usize);

/// The policy's id of texture `t` (its address; [`Tbdr::spec_live`] catches reuse).
pub(crate) fn spec_id(t: &Arc<Texture>) -> u64 {
    Arc::as_ptr(t) as usize as u64
}

/// The policy's key of one aspect ([`tbdrspec::ASPECT_COLOR`], [`tbdrspec::ASPECT_DEPTH`],
/// [`tbdrspec::ASPECT_STENCIL`]) of attachment view `view` of `parent` over `layers`.
pub(crate) fn spec_key(
    parent: &Arc<Texture>,
    view: &Arc<Texture>,
    layers: Layers,
    aspect: u8,
) -> Key {
    use std::hash::{Hash, Hasher};
    debug_assert!(matches!(
        aspect,
        tbdrspec::ASPECT_COLOR | tbdrspec::ASPECT_DEPTH | tbdrspec::ASPECT_STENCIL
    ));
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (
        Arc::as_ptr(view) as usize,
        layers.first,
        layers.count,
        aspect,
    )
        .hash(&mut h);
    Key {
        parent: spec_id(parent),
        view: h.finish(),
        aspect,
    }
}

/// A recently resolved multisampled texture ([`Tbdr`]'s `resolve_hist`).
pub(crate) struct ResolveHist {
    src: std::sync::Weak<Texture>,
    scratch: Arc<Texture>,
    /// The attachment set ([`pass_sig`]) of the latest pass that attached `src`.
    last_sig: Option<u64>,
    /// The attachment set of the pass that preceded `src`'s last ResolveSubresource: only
    /// a pass with this set resolves into the scratch (None: every pass attaching `src`).
    /// Each resolve is a full-size store of `src` (Godot Forward+ attaches its MSAA
    /// colour in several passes a frame and resolves it once); a wrong guess costs the
    /// plain resolve (a load of every sample) and is corrected at that ResolveSubresource.
    predicted: Option<u64>,
}

/// A pass's attachment set: its colour and depth textures (parents), by identity.
pub(crate) fn pass_sig<'a>(
    parents: impl IntoIterator<Item = Option<&'a Arc<Texture>>>,
    depth: Option<&Arc<Texture>>,
) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for p in parents {
        p.map(Arc::as_ptr).hash(&mut h);
    }
    depth.map(Arc::as_ptr).hash(&mut h);
    h.finish()
}

/// Bytes an attachment moves per load or store: the render area of every layer.
pub(crate) fn att_bytes(t: &Texture, (w, h): (u32, u32), layers: Layers) -> u64 {
    u64::from(w)
        * u64::from(h)
        * u64::from(t.samples().max(1))
        * u64::from(layers.count.max(1))
        * t.format().bytes_per_pixel() as u64
}

/// Depth and stencil bytes per load or store for a depth(/stencil) attachment.
///
/// `Depth32FloatStencil8` has a 4 B/px float depth plane and a 1 B/px stencil plane (its
/// [`PixelFormat::bytes_per_pixel`] is the 8-byte buffer packing stride, 4 B + 1 B + 3 B pad).
pub(crate) fn ds_aspect_bytes(
    format: vmmate_metal::PixelFormat,
    (w, h): (u32, u32),
    samples: u32,
    layers: Layers,
) -> (u64, u64) {
    let px =
        u64::from(w) * u64::from(h) * u64::from(samples.max(1)) * u64::from(layers.count.max(1));
    match format {
        vmmate_metal::PixelFormat::Depth32FloatStencil8 => (px * 4, px),
        vmmate_metal::PixelFormat::Depth32Float => (px * 4, 0),
        vmmate_metal::PixelFormat::Depth16Unorm => (px * 2, 0),
        _ => (px * format.bytes_per_pixel() as u64, 0),
    }
}

/// Aspect bitmask loaded (`Load::Load`) when `encode_clears` flushes a partial
/// `ClearDepthStencilView` (`VMMATE_TBDR_ASPECT=1`).
pub(crate) fn partial_ds_clear_read_mask(
    format: vmmate_metal::PixelFormat,
    depth_cleared: bool,
    stencil_cleared: bool,
) -> u8 {
    let mut mask = 0;
    if !depth_cleared && format.is_depth() {
        mask |= tbdrspec::ASPECT_DEPTH;
    }
    if !stencil_cleared && format.has_stencil() {
        mask |= tbdrspec::ASPECT_STENCIL;
    }
    mask
}

/// Replaces every slot matching `from` (by pointer identity) with `to` in `cs_srvs`, `cs_uavs`
/// (preserving each slot's view aspect mask) and `ps_uavs`.
fn replace_bound_slots<T>(
    cs_srvs: &mut [Option<(Arc<T>, u8)>],
    cs_uavs: &mut [Option<(Arc<T>, u8)>],
    ps_uavs: &mut [Option<Arc<T>>],
    from: &Arc<T>,
    to: &Arc<T>,
) {
    for slot in cs_srvs.iter_mut().chain(cs_uavs.iter_mut()).flatten() {
        if Arc::ptr_eq(&slot.0, from) {
            slot.0 = to.clone();
        }
    }
    for slot in ps_uavs.iter_mut().flatten() {
        if Arc::ptr_eq(slot, from) {
            *slot = to.clone();
        }
    }
}

/// Bytes an attachment (all aspects combined) moves per load or store.
pub(crate) fn tex_bytes(t: &Texture, size: (u32, u32), layers: Layers) -> u64 {
    if t.format().is_depth() {
        let (d, s) = ds_aspect_bytes(t.format(), size, t.samples(), layers);
        d + s
    } else {
        att_bytes(t, size, layers)
    }
}

impl Tbdr {
    pub(crate) fn new(mode: Mode) -> Tbdr {
        let report = vmmate_brand::var("VMMATE_GPU_STATS")
            .or_else(|_| vmmate_brand::var("VMMATE_D3D_PROFILE"))
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&s| s > 0)
            .map(|s| {
                Box::new(Report {
                    period: Duration::from_secs(if s == 1 { 2 } else { s }),
                    since: Instant::now(),
                    t: Traffic::default(),
                    trace: None,
                    ids: Vec::new(),
                    graph: Graph::new(),
                    enc_live: false,
                    last_midpass_break: None,
                })
            });
        let spec_aspect = matches!(
            vmmate_brand::var("VMMATE_TBDR_ASPECT")
                .ok()
                .as_deref()
                .map(str::trim),
            Some("1" | "on")
        );
        let mut spec = Policy::new(match mode {
            Mode::Off => tbdrspec::Mode::Off,
            _ => tbdrspec::Mode::parse(std::env::var("VMMATE_TBDR_SPEC").ok().as_deref()),
        });
        spec.set_aspect_aware(spec_aspect);
        spec.set_census(report.is_some());
        Tbdr {
            mode,
            open: None,
            held_discards: Vec::new(),
            pending_resolves: Vec::new(),
            hint: None,
            pass_hint: None,
            resolve_hist: Vec::new(),
            clears_pinned: false,
            cs_srvs: Vec::new(),
            cs_uavs: Vec::new(),
            ps_uavs: Vec::new(),
            reopen_why: None,
            report,
            spec,
            spec_live: HashMap::new(),
            standins: Vec::new(),
            spec_t: tbdrspec::Stats::default(),
            spec_newly: Vec::new(),
            spec_uses: Vec::new(),
            spec_atts: Vec::new(),
            spec_decs: Vec::new(),
            spec_bound: Vec::new(),
            spec_aspect,
            purge: Vec::new(),
            census_shapes: HashMap::new(),
            blind: dsblind::Policy::new(match mode {
                Mode::Off => dsblind::Mode::Off,
                _ => dsblind::Mode::parse(std::env::var("VMMATE_TBDR_BLIND").ok().as_deref()),
            }),
            blind_pass: 0,
            keep: mode != Mode::Off
                && !matches!(
                    std::env::var("VMMATE_TBDR_KEEP")
                        .ok()
                        .as_deref()
                        .map(str::trim),
                    Some("0" | "off")
                ),
            spec_n12_off: false,
            clear_elide: clearelide::Tracker::new(clearelide::parse_switch(
                vmmate_brand::var("VMMATE_GPU_CLEAR_ELIDE").ok().as_deref(),
            )),
            clear_live: HashMap::new(),
            cover_mode: match mode {
                Mode::Off => crate::cover::CoverMode::Off,
                _ => crate::cover::CoverMode::from_env(),
            },
            cover_stats: crate::cover::CoverStats::default(),
            pending_pg_srvs: Vec::new(),
            pending_pg_opaque: false,
            lazy_depth: lazydepth::Tracker::new(lazydepth::Mode::parse(
                vmmate_brand::var("VMMATE_GPU_LAZY_DEPTH").ok().as_deref(),
            )),
            lazy_depth_live: HashMap::new(),
        }
    }

    pub(crate) fn on(&self) -> bool {
        self.mode != Mode::Off
    }

    pub(crate) fn cover_mode(&self) -> crate::cover::CoverMode {
        self.cover_mode
    }

    pub(crate) fn cover_on(&self) -> bool {
        self.cover_mode.is_on() && self.on()
    }

    pub(crate) fn cover_observing(&self) -> bool {
        self.cover_mode.is_observing() && self.on()
    }

    pub(crate) fn set_cover_mode(&mut self, mode: crate::cover::CoverMode) {
        self.cover_mode = mode;
        self.cover_stats = crate::cover::CoverStats::default();
        self.pending_pg_srvs.clear();
        self.pending_pg_opaque = false;
        if let Some(t) = self.t() {
            t.cover = crate::cover::CoverStats::default();
        }
    }

    pub(crate) fn cover_stats(&self) -> crate::cover::CoverStats {
        self.cover_stats
    }

    pub(crate) fn record_cover_proved(&mut self, slots: u32, bytes: u64, is_static: bool) {
        self.cover_stats.record_proved(slots, bytes, is_static);
        if let Some(t) = self.t() {
            t.cover.record_proved(slots, bytes, is_static);
        }
    }

    pub(crate) fn record_cover_rejected(&mut self, why: crate::cover::CoverReject) {
        self.cover_stats.record_rejected(why);
        if let Some(t) = self.t() {
            t.cover.record_rejected(why);
        }
    }

    pub(crate) fn queue_pg_srv(&mut self, stage: u8, slot: u32, parent: Option<u64>) {
        self.pending_pg_srvs.push((stage, slot, parent));
    }

    pub(crate) fn queue_pg_opaque(&mut self) {
        self.pending_pg_opaque = true;
    }

    pub(crate) fn flush_pg_srvs(&mut self) {
        let opaque = std::mem::take(&mut self.pending_pg_opaque);
        if self.pending_pg_srvs.is_empty() && !opaque {
            return;
        }
        let queued = std::mem::take(&mut self.pending_pg_srvs);
        if let Some(g) = self.pg() {
            for (stage, slot, parent) in queued {
                g.srv(stage, slot, parent);
            }
            if opaque {
                g.opaque();
            }
        }
    }

    /// Drops queued pass-graph events for an unopened lazy G-COVER pass. Safe on both
    /// `FailureAction::Skip` (pass aborted with no pass-graph node / draws) and 0-draw
    /// `loads_only()` `EndPass` (no Metal encoder or GPU draw was created; 880 L2).
    pub(crate) fn clear_pg_srvs(&mut self) {
        self.pending_pg_srvs.clear();
        self.pending_pg_opaque = false;
    }

    /// Rolls back TBDR/TB2 tracking for G-COVER-upgraded colour slots (`cover_mask`) when a
    /// freshly opened encoder aborts before emitting its first draw (880 M1): marks those
    /// slots dead/non-speculative (matching `Store::DontCare` set on the encoder so old
    /// memory stays intact) and records `CoverReject::Other`.
    pub(crate) fn rollback_cover_slots(&mut self, cover_mask: u8) {
        self.record_cover_rejected(crate::cover::CoverReject::Other);
        let Tbdr { open, spec, .. } = self;
        if let Some(o) = open.as_mut() {
            for (i, a) in &mut o.colors {
                if (cover_mask & (1u8 << *i)) != 0 {
                    if a.spec {
                        spec.exact_kill(a.key);
                        a.spec = false;
                    }
                    a.dead = true;
                }
            }
        }
    }

    pub(crate) fn report_on(&self) -> bool {
        self.report.is_some()
    }

    /// Marks that a render pass encoder is now open (so its eventual end is counted once).
    pub(crate) fn note_encoder_opened(&mut self) {
        if let Some(r) = self.report.as_mut() {
            r.enc_live = true;
        }
    }

    /// Clears `enc_live` when an encoder closes outside a break-recording path (e.g. `cut()`).
    pub(crate) fn clear_enc_live(&mut self) {
        if let Some(r) = self.report.as_mut() {
            r.enc_live = false;
        }
    }

    /// Records the cause ending the currently live render pass encoder (no-op if stats are
    /// off or this encoder's break was already recorded).
    pub(crate) fn note_break(&mut self, cause: BreakCause, midpass: bool) {
        let Some(r) = self.report.as_mut() else {
            return;
        };
        if !r.enc_live {
            return;
        }
        r.enc_live = false;
        r.t.breaks.record(cause);
        if midpass {
            r.last_midpass_break = Some(cause);
        }
    }

    /// [`Self::note_break`] for an out-of-pass clear-only encoder flushed by `class`.
    pub(crate) fn note_clear_break(&mut self, class: FlushClass, midpass: bool) {
        let Some(r) = self.report.as_mut() else {
            return;
        };
        if !r.enc_live {
            return;
        }
        r.enc_live = false;
        r.t.breaks.record_clear(class);
        if midpass {
            r.last_midpass_break = Some(BreakCause::ClearOnly);
        }
    }

    /// Attributes a mid-pass reopen (`pass.opened == true` in `open_pass`) to the break
    /// cause that ended the active pass.
    pub(crate) fn note_reopen(&mut self) {
        let Some(r) = self.report.as_mut() else {
            return;
        };
        let cause = r.last_midpass_break.take().unwrap_or(BreakCause::Other);
        r.t.breaks.record_reopen(cause);
    }

    /// Notes an elided redundant clear in the stats traffic counters.
    pub(crate) fn note_elided_clear(&mut self) {
        self.clear_elide.note_elided();
        if let Some(t) = self.t() {
            t.elided_clears += 1;
        }
    }

    /// Forgets any dead texture previously tracked at `parent`'s address and returns its
    /// policy id without inserting a new `Weak` into `clear_live`.
    pub(crate) fn clear_elide_prepare(&mut self, parent: &Arc<Texture>) -> u64 {
        let id = spec_id(parent);
        if self
            .clear_live
            .get(&id)
            .is_some_and(|w| w.strong_count() == 0)
        {
            self.clear_live.remove(&id);
            self.clear_elide.forget(id);
        }
        id
    }

    /// Ensures `parent` has a `Weak` liveness guard in `clear_live` iff `clear_elide`
    /// currently holds state (`entries` or `pinned`) for it; strictly bounded by
    /// `clearelide::MAX_PARENTS + clearelide::MAX_PINNED`.
    pub(crate) fn clear_elide_track(&mut self, parent: &Arc<Texture>) -> u64 {
        let id = self.clear_elide_prepare(parent);
        if !self.clear_elide.is_tracked(id) {
            return id;
        }
        if !self.clear_live.contains_key(&id) {
            if self.clear_live.len() >= clearelide::MAX_PARENTS + clearelide::MAX_PINNED {
                self.prune_clear_live();
            }
            self.clear_live.insert(id, Arc::downgrade(parent));
        }
        id
    }

    /// True when `clear_live` has no tracked entries (O(1) fast-path guard for `Cmd::Destroy`).
    #[inline]
    pub(crate) fn clear_live_is_empty(&self) -> bool {
        self.clear_live.is_empty()
    }

    /// Marks `parent` permanently ineligible for redundant-clear elision (until its `Arc`
    /// drops), tracking its liveness in `clear_live` within `clearelide::MAX_PINNED`.
    pub(crate) fn clear_elide_pin(&mut self, parent: &Arc<Texture>) {
        if !self.clear_elide.enabled() || self.clear_elide.pinned_overflow() {
            return;
        }
        let id = self.clear_elide_prepare(parent);
        if self.clear_elide.pinned_len() >= clearelide::MAX_PINNED {
            self.prune_clear_live();
        }
        self.clear_elide.mark_ineligible(id);
        if self.clear_elide.pinned_overflow() {
            self.clear_live.clear();
            return;
        }
        self.clear_elide_track(parent);
    }

    /// Propagates clear-elide invalidation/pinning across `swap_texture(old -> new)`,
    /// bumping the epoch so any held clear queued before the swap cannot mark clean.
    pub(crate) fn clear_elide_swap(&mut self, old: &Arc<Texture>, new: &Arc<Texture>) {
        if !self.clear_elide.enabled() {
            return;
        }
        let old_id = self.clear_elide_prepare(old);
        let was_pinned = self.clear_elide.is_pinned(old_id);
        self.clear_elide.bump_epoch();
        if was_pinned {
            self.clear_elide_pin(new);
        }
    }

    /// O(1) liveness prune for a single destroyed parent id (`Cmd::Destroy`).
    pub(crate) fn prune_clear_live_one(&mut self, id: u64) {
        if self.clear_live.is_empty() {
            return;
        }
        if self
            .clear_live
            .get(&id)
            .is_some_and(|w| w.strong_count() == 0)
        {
            self.clear_live.remove(&id);
            self.clear_elide.forget(id);
        }
    }

    /// Evaluates whether a new texture should be created lazily as `Depth32Float`, pruning dead
    /// `Weak<Texture>` handles first if `active_len()` has reached `MAX_TRACKED` (M2).
    pub(crate) fn lazy_depth_should_create(&mut self, c: lazydepth::CreateCriteria) -> bool {
        if !self.lazy_depth.enabled() {
            return false;
        }
        if self.lazy_depth.active_len() >= lazydepth::MAX_TRACKED {
            self.prune_lazy_depth_live();
        }
        self.lazy_depth.should_create(c)
    }

    /// Registers an un-upgraded lazy `Depth32Float` texture and pins its `Arc` address against
    /// ABA reuse until `strong_count() == 0`.
    pub(crate) fn lazy_depth_register(
        &mut self,
        parent: &Arc<Texture>,
        object_id: u32,
        dxgi_format: u32,
        levels: u32,
        slices: u32,
    ) -> bool {
        let id = spec_id(parent);
        if self
            .lazy_depth_live
            .get(&id)
            .is_some_and(|w| w.strong_count() == 0)
        {
            self.lazy_depth_live.remove(&id);
            self.lazy_depth.forget(id);
        }
        if self
            .lazy_depth
            .register(id, object_id, dxgi_format, levels, slices)
        {
            self.lazy_depth_live.insert(id, Arc::downgrade(parent));
            true
        } else {
            false
        }
    }

    /// Removes `id` from `lazy_depth` and its liveness table for promotion to
    /// `Depth32FloatStencil8`.
    pub(crate) fn lazy_depth_take_for_upgrade(
        &mut self,
        id: u64,
        reason: lazydepth::UpgradeReason,
    ) -> Option<lazydepth::Entry> {
        let entry = self.lazy_depth.take_for_upgrade(id, reason)?;
        self.lazy_depth_live.remove(&id);
        Some(entry)
    }

    /// Repoints a lazy-depth parent if it was swapped in place while remaining `Depth32Float`.
    pub(crate) fn lazy_depth_repoint(&mut self, old: &Arc<Texture>, new: &Arc<Texture>) {
        if self.lazy_depth.is_empty() {
            return;
        }
        let old_id = spec_id(old);
        if !self.lazy_depth.is_lazy(old_id) {
            return;
        }
        let new_id = spec_id(new);
        self.lazy_depth_live.remove(&old_id);
        self.lazy_depth.repoint_parent(old_id, new_id);
        self.lazy_depth_live.insert(new_id, Arc::downgrade(new));
    }

    /// O(1) liveness prune for a single destroyed lazy-depth parent (`Cmd::Destroy`).
    pub(crate) fn prune_lazy_depth_live_one(&mut self, id: u64) {
        if self.lazy_depth_live.is_empty() {
            return;
        }
        if self
            .lazy_depth_live
            .get(&id)
            .is_some_and(|w| w.strong_count() == 0)
        {
            self.lazy_depth_live.remove(&id);
            self.lazy_depth.forget(id);
        }
    }

    /// Prunes dead `Weak<Texture>` entries from `lazy_depth_live` and forgets them in
    /// `lazy_depth` once `strong_count() == 0`.
    pub(crate) fn prune_lazy_depth_live(&mut self) {
        if self.lazy_depth_live.is_empty() {
            return;
        }
        let Tbdr {
            lazy_depth_live,
            lazy_depth,
            ..
        } = self;
        lazy_depth_live.retain(|id, w| {
            if w.strong_count() == 0 {
                lazy_depth.forget(*id);
                false
            } else {
                lazy_depth.is_lazy(*id)
            }
        });
    }

    /// Forgets `id` from `spec_live`, TB2 `spec`, and `dsblind` (used when a texture changes
    /// Metal format in place during lazy depth-stencil promotion).
    pub(crate) fn spec_forget_id(&mut self, id: u64) {
        self.spec_live.remove(&id);
        self.spec.forget(id);
        self.blind.forget(id);
    }

    /// Prunes dead `Weak<Texture>` entries (and live entries no longer referenced by
    /// `clear_elide`) from `clear_live`, forgetting them from `clear_elide` only once
    /// `strong_count() == 0`.
    pub(crate) fn prune_clear_live(&mut self) {
        if self.clear_live.is_empty() {
            return;
        }
        let Tbdr {
            clear_live,
            clear_elide,
            ..
        } = self;
        clear_live.retain(|id, w| {
            if w.strong_count() == 0 {
                clear_elide.forget(*id);
                false
            } else {
                clear_elide.is_tracked(*id)
            }
        });
    }

    /// Clears pending mid-pass reopen attribution at a D3D pass boundary (`BeginPass`/`EndPass`).
    pub(crate) fn note_pass_boundary(&mut self) {
        if let Some(r) = self.report.as_mut() {
            r.last_midpass_break = None;
        }
    }

    /// Updates cached compute/pixel texture bindings when a texture is recreated in place
    /// (`Executor::swap_texture`), preserving compute view aspect masks (F5).
    pub(crate) fn replace_texture(&mut self, from: &Arc<Texture>, to: &Arc<Texture>) {
        replace_bound_slots(
            &mut self.cs_srvs,
            &mut self.cs_uavs,
            &mut self.ps_uavs,
            from,
            to,
        );
        if !self.pending_pg_srvs.is_empty() {
            let old = spec_id(from);
            let new = spec_id(to);
            for (_, _, p) in &mut self.pending_pg_srvs {
                if *p == Some(old) {
                    *p = Some(new);
                }
            }
        }
    }

    fn trace(&mut self) -> Option<&mut Vec<TraceLine>> {
        self.report.as_mut().and_then(|r| r.trace.as_mut())
    }

    /// An ER1 decision on a draw after UAV writes (None: the encoder continues).
    pub(crate) fn note_er1(&mut self, split: Option<vmmate_gpucmd::resume::Split>) {
        use vmmate_gpucmd::resume::Split;
        if let Some(t) = self.t() {
            match split {
                None => t.er1_kept += 1,
                Some(Split::Conflict) => t.er1_conflict += 1,
                Some(Split::Opaque) => t.er1_opaque += 1,
            }
        }
    }

    /// An ER2 event (`resume::Er2Event`).
    pub(crate) fn note_er2(&mut self, what: crate::hazard::Event) {
        if let Some(t) = self.t() {
            t.er2[what as usize] += 1;
        }
    }

    /// A pass on the previous pass's textures opens its own encoder (ER1).
    pub(crate) fn note_unmerged(&mut self, why: crate::resume::Unmerged) {
        self.reopen_why = Some(why);
        if let Some(t) = self.t() {
            t.er1_unmerged[why as usize] += 1;
        }
    }

    /// A pass continued the lingering encoder through other views of its textures (ER1).
    pub(crate) fn note_merged_by_parent(&mut self) {
        if let Some(t) = self.t() {
            t.er1_by_parent += 1;
        }
    }

    /// Held clears encoded because of command `op` (traced frame).
    pub(crate) fn note_flush(&mut self, op: u16) {
        if let Some(tr) = self.trace() {
            tr.push(TraceLine::note(format!("held clears flushed by {op:02x}")));
        }
    }

    /// A non-pass command of the traced frame (`VMMATE_GPU_STATS`): opcode `op`.
    pub(crate) fn note_op(&mut self, op: u16) {
        if let Some(tr) = self.trace() {
            match tr.last_mut() {
                Some(l) if !l.encoder && l.text.starts_with("ops") => {
                    l.text += &format!(" {op:02x}");
                }
                _ => tr.push(TraceLine::note(format!("ops {op:02x}"))),
            }
        }
    }

    fn t(&mut self) -> Option<&mut Traffic> {
        self.report.as_mut().map(|r| &mut r.t)
    }

    pub(crate) fn note_pass(&mut self) {
        if let Some(t) = self.t() {
            t.passes += 1;
        }
    }

    pub(crate) fn note_merged(&mut self) {
        if let Some(t) = self.t() {
            t.merged += 1;
        }
    }

    /// The pass graph is fed (the stats report is on).
    pub(crate) fn pg_on(&self) -> bool {
        self.report.is_some()
    }

    fn pg(&mut self) -> Option<&mut Graph> {
        self.report.as_mut().map(|r| &mut r.graph)
    }

    pub(crate) fn pg_barrier(&mut self, b: Barrier) {
        if let Some(g) = self.pg() {
            g.barrier(b);
        }
    }

    /// The open pass writes or reads memory the graph cannot name.
    pub(crate) fn pg_opaque(&mut self) {
        if let Some(g) = self.pg() {
            g.opaque();
        }
    }

    /// Core command `cmd` runs: a barrier for the graph unless it is state, a create or a draw;
    /// `texture`: it writes a texture (an update of one is not a buffer update).
    pub(crate) fn pg_core(&mut self, cmd: &Cmd<'_>, texture: bool) {
        if let Some(g) = self.pg()
            && let Some(b) = passgraph::core_barrier(cmd)
        {
            g.barrier(if texture { Barrier::Encoder } else { b });
        }
    }

    /// [`Self::pg_core`] for an extended command.
    pub(crate) fn pg_ext(&mut self, cmd: &vmmate_gpucmd::Ext<'_>) {
        if let Some(g) = self.pg()
            && let Some(b) = passgraph::ext_barrier(cmd)
        {
            g.barrier(b);
        }
    }

    /// A clear-only encoder on these attachments (view, parent, layers, load per aspect).
    pub(crate) fn pg_clear(&mut self, atts: &[PgAtt]) {
        if let Some(g) = self.pg() {
            g.pass(atts);
        }
    }

    pub(crate) fn note_discard(&mut self) {
        if let Some(t) = self.t() {
            t.discards += 1;
        }
    }

    pub(crate) fn note_discard_load(&mut self) {
        if let Some(t) = self.t() {
            t.discard_loads += 1;
        }
    }

    fn note_load<T>(&mut self, l: &Load<T>, bytes: u64) {
        if let Some(t) = self.t() {
            match l {
                Load::Load => {
                    t.loads += 1;
                    t.load_bytes += bytes;
                }
                Load::Clear(_) => t.clears += 1,
                Load::DontCare => t.dontcare_loads += 1,
            }
            t.stores += 1;
            t.store_bytes += bytes;
        }
    }

    /// An encoder that only clears (stored, never deferred): forgets the open encoder.
    pub(crate) fn clear_encoder(&mut self, views: &[(&Texture, Layers)]) {
        if let Some(r) = self.report.as_mut() {
            r.enc_live = false;
        }
        if let Some(tr) = self.trace() {
            let v: Vec<String> = views
                .iter()
                .map(|(t, _)| format!("{:?}", t.format()))
                .collect();
            tr.push(TraceLine::encoder(format!("clear-only: {}", v.join(" "))));
        }
        self.open = None;
        if let Some(t) = self.t() {
            t.encoders += 1;
            t.clear_encoders += 1;
            for (v, l) in views {
                t.clears += 1;
                t.stores += 1;
                t.store_bytes += tex_bytes(v, (v.width(), v.height()), *l);
            }
        }
    }

    pub(crate) fn note_tile_cost(&mut self, cost: vmmate_metal::PassColorCost) {
        if let Some(t) = self.t() {
            t.tile.tiers[cost.tier as usize] += 1;
            t.tile.max_bps = t
                .tile
                .max_bps
                .max(cost.bytes_per_sample.min(u16::MAX as usize) as u16);
            t.tile.max_bpp = t
                .tile
                .max_bpp
                .max(cost.bytes_per_pixel.min(u16::MAX as usize) as u16);
        }
    }

    pub(crate) fn note_tile_rejected(&mut self) {
        if let Some(t) = self.t() {
            t.tile.rejected += 1;
        }
    }

    pub(crate) fn note_tile_degraded(&mut self) {
        if let Some(t) = self.t() {
            t.tile.degraded += 1;
        }
    }

    /// Any other encoder whose stores are not deferred (resolves, clears): forgets the
    /// open encoder.
    pub(crate) fn other_encoder(&mut self) {
        if let Some(r) = self.report.as_mut() {
            r.enc_live = false;
        }
        self.open = None;
        self.pg_barrier(Barrier::Encoder);
    }

    /// A pass encoder was opened with these attachments (colour slot, view, parent key,
    /// layers, load), depth / stencil likewise; `deferred`: its stores may still change.
    #[allow(clippy::type_complexity, reason = "attachment tuples, one call site")]
    pub(crate) fn opened(
        &mut self,
        size: (u32, u32),
        colors: &[(usize, &Arc<Texture>, &Arc<Texture>, Layers, Load)],
        depth: Option<(&Arc<Texture>, &Arc<Texture>, Layers, Load<f64>, Load<u32>)>,
        deferred: bool,
    ) {
        if let Some(t) = self.t() {
            t.encoders += 1;
        }
        let why = self.reopen_why.take();
        let tracing = self.report.as_ref().is_some_and(|r| r.trace.is_some());
        let mut id = |p: &Arc<Texture>| {
            let Some(r) = self.report.as_mut().filter(|r| r.trace.is_some()) else {
                return 0;
            };
            let k = Arc::as_ptr(p) as usize;
            match r.ids.iter().position(|&x| x == k) {
                Some(n) => n,
                None => {
                    r.ids.push(k);
                    r.ids.len() - 1
                }
            }
        };
        let mut ids: Vec<usize> = Vec::new();
        if tracing {
            ids.extend(colors.iter().map(|&(_, _, p, _, _)| id(p)));
            if let Some((_, p, _, _, _)) = depth {
                ids.push(id(p));
            }
        }
        if let Some(tr) = self.trace() {
            let ld = |l: Load<()>| match l {
                Load::Load => "L",
                Load::Clear(_) => "C",
                Load::DontCare => "-",
            };
            let mut line = format!("{}x{}:", size.0, size.1);
            for (n, &(i, v, _, layers, load)) in colors.iter().enumerate() {
                line += &format!(
                    " c{i}={:?}x{}/{}#{}:{}",
                    v.format(),
                    v.samples(),
                    layers.count,
                    ids[n],
                    ld(kind(&load))
                );
            }
            if let Some((v, _, _, dl, sl)) = depth {
                line += &format!(
                    " ds={:?}x{}#{}:{}{}",
                    v.format(),
                    v.samples(),
                    ids[colors.len()],
                    ld(kind(&dl)),
                    ld(kind(&sl))
                );
            }
            if !deferred {
                line += " (not deferred)";
            }
            if let Some(w) = why {
                line += &format!(" (after {})", w.name());
            }
            tr.push(TraceLine::encoder(line));
        }
        let mut enc = OpenEnc::default();
        for &(i, v, parent, layers, load) in colors {
            let bytes = att_bytes(v, size, layers);
            self.note_load(&load, bytes);
            enc.colors.push((
                i,
                Att {
                    view: v.clone(),
                    parent: parent.clone(),
                    layers,
                    bytes,
                    dead: false,
                    key: spec_key(parent, v, layers, tbdrspec::ASPECT_COLOR),
                    spec: false,
                    memoryless: false,
                    load: kind(&load),
                    keep: false,
                    blind: false,
                },
            ));
        }
        if let Some((v, parent, layers, dl, sl)) = depth {
            // Depth32Float_Stencil8 & co.: split the bytes between the two aspects.
            let stencil = v.format().has_stencil();
            let (dbytes, sbytes) = ds_aspect_bytes(v.format(), size, v.samples(), layers);
            self.note_load(&dl, dbytes);
            let att = |bytes, aspect, load| Att {
                view: v.clone(),
                parent: parent.clone(),
                layers,
                bytes,
                dead: false,
                key: spec_key(parent, v, layers, aspect),
                spec: false,
                memoryless: false,
                load,
                keep: false,
                blind: false,
            };
            enc.depth = Some(att(dbytes, tbdrspec::ASPECT_DEPTH, kind(&dl)));
            if stencil {
                self.note_load(&sl, sbytes);
                enc.stencil = Some(att(sbytes, tbdrspec::ASPECT_STENCIL, kind(&sl)));
            }
        }
        if self.pg_on() {
            let mut atts: Vec<PgAtt> = colors
                .iter()
                .map(|&(i, v, parent, layers, load)| PgAtt {
                    parent: spec_id(parent),
                    view: Arc::as_ptr(v) as usize as u64,
                    slot: i as u8,
                    load: pg_load(&load),
                    bytes: att_bytes(v, size, layers),
                })
                .collect();
            if let Some((v, parent, layers, dl, sl)) = depth {
                let (dbytes, sbytes) = ds_aspect_bytes(v.format(), size, v.samples(), layers);
                let a = |slot, load, bytes| PgAtt {
                    parent: spec_id(parent),
                    view: Arc::as_ptr(v) as usize as u64,
                    slot,
                    load,
                    bytes,
                };
                atts.push(a(passgraph::DEPTH_SLOT, pg_load(&dl), dbytes));
                if sbytes > 0 {
                    atts.push(a(passgraph::STENCIL_SLOT, pg_load(&sl), sbytes));
                }
            }
            let uavs = self.ps_uavs.iter().any(Option::is_some);
            if let Some(g) = self.pg() {
                g.pass(&atts);
                if uavs {
                    g.opaque();
                }
            }
        }
        enc.resolvable = self.pending_resolves.clone();
        let direct = enc.resolvable.iter().any(|r| r.direct);
        if let Some(tr) = self.trace()
            && !enc.resolvable.is_empty()
            && let Some(l) = tr.last_mut()
        {
            l.text.push_str(if direct {
                " (resolves into the hinted target)"
            } else {
                " (resolves into scratch)"
            });
        }
        self.open = deferred.then_some(enc);
    }

    /// The open encoder takes another pass (merged): what the exact reductions skipped is
    /// stored again (predicted stores stay DontCare).
    pub(crate) fn revive(&mut self, enc: Option<&mut RenderEncoder>) -> u64 {
        let Some(o) = self.open.as_mut() else {
            return 0;
        };
        let mut revived = 0u64;
        let mut bytes = 0u64;
        let mut enc = enc;
        for (which, a) in o.atts_mut() {
            // a predicted store is about the encoder's final contents, which the merged pass
            // only extends in tile memory (the history was learned with the same merges)
            if !a.dead || a.memoryless || a.spec || a.blind {
                continue;
            }
            a.dead = false;
            revived += 1;
            bytes += a.bytes;
            if let Some(e) = enc.as_deref_mut() {
                restore(e, which, a);
            }
        }
        if let Some(t) = self.t() {
            t.dontcare_stores = t.dontcare_stores.saturating_sub(revived);
            t.saved_store_bytes = t.saved_store_bytes.saturating_sub(bytes);
        }
        revived
    }

    /// The open encoder's attachments whose whole contents `what` makes dead get a
    /// DontCare store. `color`: colour attachments may match; `depth` / `stencil`: those
    /// aspects. Call only while the encoder lingers (no pass open, nothing encoded
    /// since its last pass).
    pub(crate) fn kill(
        &mut self,
        enc: &mut RenderEncoder,
        what: Kill<'_>,
        (color, depth, stencil): (bool, bool, bool),
    ) -> u64 {
        let Tbdr {
            report, open, spec, ..
        } = self;
        let mut trace = report.as_mut().and_then(|r| r.trace.as_mut());
        let Some(o) = open.as_mut() else {
            return 0;
        };
        let hit = |a: &Att| match what {
            Kill::View(v, l) => Arc::ptr_eq(&a.view, v) && a.layers == l,
            Kill::Discard(d) => d.covers(&a.view, &a.parent, a.layers),
        };
        let mut n = 0u64;
        let mut bytes = 0u64;
        let mut mark = |which: Attachment, a: &mut Att| {
            if hit(a) && (!a.dead || a.spec) {
                // (a predicted DontCare store becomes an exact one)
                spec.exact_kill(a.key);
                a.dead = true;
                a.spec = false;
                enc.set_store(which, Store::DontCare);
                if let Some(Some(tr)) = trace.as_mut().map(|t| t.last_mut()) {
                    tr.text.push_str(&format!(" [{which:?} store skipped]"));
                }
                n += 1;
                bytes += a.bytes;
            }
        };
        if color {
            for (i, a) in o.colors.iter_mut() {
                mark(Attachment::Color(*i), a);
            }
        }
        if depth && let Some(a) = o.depth.as_mut() {
            mark(Attachment::Depth, a);
        }
        if stencil && let Some(a) = o.stencil.as_mut() {
            mark(Attachment::Stencil, a);
        }
        if let Some(t) = self.t() {
            t.dontcare_stores += n;
            t.saved_store_bytes += bytes;
        }
        n
    }

    /// Prunes dead texture weak references, forgetting them in both `spec` and `blind`.
    fn prune_live(&mut self) {
        let Tbdr {
            spec_live,
            spec,
            blind,
            ..
        } = self;
        spec_live.retain(|id, w| {
            let alive = w.strong_count() > 0;
            if !alive {
                spec.forget(*id);
                blind.forget(*id);
            }
            alive
        });
    }

    /// The policy's frame end: transient textures, counters.
    fn spec_frame(&mut self) {
        if !self.spec.mode.observes() {
            return;
        }
        let newly = self.spec.frame();
        self.spec_newly.extend(newly);
        let s = self.spec.take_stats();
        let t = &mut self.spec_t;
        t.spec_stores += s.spec_stores;
        t.spec_bytes += s.spec_bytes;
        t.revived += s.revived;
        t.hits += s.hits;
        t.misses += s.misses;
        t.dead_stores += s.dead_stores;
        t.dead_bytes += s.dead_bytes;
        t.memoryless += s.memoryless;
        t.transients = s.transients;
        t.transient_bytes = s.transient_bytes;
    }

    /// The policy's id of `t`, after forgetting a texture that had the same address.
    pub(crate) fn spec_track(&mut self, t: &Arc<Texture>) -> u64 {
        let id = spec_id(t);
        match self.spec_live.get(&id) {
            Some(w) if w.strong_count() > 0 => {}
            Some(_) => {
                self.spec.forget(id);
                self.blind.forget(id);
                self.spec_live.insert(id, Arc::downgrade(t));
            }
            None => {
                self.spec_live.insert(id, Arc::downgrade(t));
            }
        }
        id
    }

    /// A Present: counts the frame and prints the report when its period is over.
    pub(crate) fn frame(&mut self) {
        self.spec_frame();
        if !self.spec_live.is_empty() {
            self.prune_live();
        }
        self.blind.frame();
        self.blind_pass = 0;
        self.prune_clear_live();
        self.prune_lazy_depth_live();
        let Some(r) = self.report.as_mut() else {
            return;
        };
        r.t.frames += 1;
        r.graph.frame();
        if let Some(tr) = r.trace.take() {
            let n = count_trace_encoders(&tr);
            eprintln!("vmmate-gpu tbdr frame: {n} encoders");
            for (i, l) in tr.iter().enumerate() {
                eprintln!("vmmate-gpu tbdr   {i}: {}", l.text);
            }
        }
        let dt = r.since.elapsed();
        if dt < r.period {
            return;
        }
        let mut t = std::mem::take(&mut r.t);
        (t.kept_stores, t.kept_bytes) = vmmate_metal::take_kept();
        let (spec_n, spec_b) = (self.spec_t.spec_stores, self.spec_t.spec_bytes);
        r.since = Instant::now();
        r.trace = Some(Vec::new());
        r.ids.clear();
        let f = t.frames.max(1) as f64;
        let mb = |b: u64| b as f64 / f / (1 << 20) as f64;
        // every DontCare store: exact reductions, TB2 predictions, KEEP and BLIND
        let dc_stores = t.dontcare_stores + spec_n + t.kept_stores + t.blind_aspects;
        let dc_bytes = t.saved_store_bytes + spec_b + t.kept_bytes + t.blind_bytes;
        eprintln!(
            "vmmate-gpu tbdr {:.1}s: {} frames ({:.1}/s); per frame: passes {:.1} (merged {:.1}), encoders {:.1} (clear-only {:.1}); \
             attachment loads {:.1} ({:.2} MB), clears {:.1}, dontcare {:.1}; stores {:.1} ({:.2} MB), dontcare {:.1} ({:.2} MB saved: \
             exact {:.1}, spec {:.1}, keep {:.1}, blind {:.1}); blind splits {:.2}; \
             discards {:.1} (loads skipped {:.1}); in-pass resolves {:.1} ({:.2} MB loads saved); tile traffic {:.2} MB/frame",
            dt.as_secs_f64(),
            t.frames,
            t.frames as f64 / dt.as_secs_f64(),
            t.passes as f64 / f,
            t.merged as f64 / f,
            t.encoders as f64 / f,
            t.clear_encoders as f64 / f,
            t.loads as f64 / f,
            mb(t.load_bytes),
            t.clears as f64 / f,
            t.dontcare_loads as f64 / f,
            t.stores.saturating_sub(dc_stores) as f64 / f,
            mb(t.store_bytes.saturating_sub(dc_bytes)),
            dc_stores as f64 / f,
            mb(dc_bytes),
            t.dontcare_stores as f64 / f,
            spec_n as f64 / f,
            t.kept_stores as f64 / f,
            t.blind_aspects as f64 / f,
            t.blind_splits as f64 / f,
            t.discards as f64 / f,
            t.discard_loads as f64 / f,
            t.inpass_resolves as f64 / f,
            mb(t.saved_load_bytes),
            mb((t.load_bytes + t.store_bytes).saturating_sub(dc_bytes)),
        );
        if t.breaks.total_breaks() > 0 || t.breaks.total_reopens() > 0 {
            eprintln!("{}", t.breaks.format_line(t.frames));
        }
        if t.elided_clears > 0 {
            eprintln!(
                "vmmate-gpu tbdr clear-elide: per frame {:.1} ({} total)",
                t.elided_clears as f64 / f,
                t.elided_clears,
            );
        }
        if let Some(line) = t.cover.format_line(self.cover_mode, t.frames) {
            eprintln!("{line}");
        }
        if t.tile.max_bpp > 32
            || t.tile.rejected > 0
            || t.tile.degraded > 0
            || t.tile.worker_failed > 0
        {
            eprintln!(
                "vmmate-gpu tbdr tile: max {} B/sample {} B/px | tiers 32x32={} 32x16={} 16x16={} >128B={} | rejected={} degraded={} worker_failed={}",
                t.tile.max_bps,
                t.tile.max_bpp,
                t.tile.tiers[vmmate_metal::TileTier::Tile32x32 as usize],
                t.tile.tiers[vmmate_metal::TileTier::Tile32x16 as usize],
                t.tile.tiers[vmmate_metal::TileTier::Tile16x16 as usize],
                t.tile.tiers[vmmate_metal::TileTier::OverTile32K as usize],
                t.tile.rejected,
                t.tile.degraded,
                t.tile.worker_failed,
            );
        }
        let u = vmmate_metal::untracked::take_stats();
        if u != vmmate_metal::untracked::Stats::default() {
            eprintln!(
                "vmmate-gpu tbdr untracked: per frame waits {:.1}, updates {:.1}, barriers {:.2}, misorder {:.2}, stalls {}",
                u.waits as f64 / f,
                u.updates as f64 / f,
                u.barriers as f64 / f,
                u.misorder as f64 / f,
                u.stalls,
            );
        }
        let (ib, xb) = r.graph.take();
        if ib.frames > 0 {
            let n = ib.frames as f64;
            let per = |v: u64| v as f64 / n;
            let mbn = |b: u64| b as f64 / n / (1 << 20) as f64;
            eprintln!(
                "vmmate-gpu tbdr reorder {:.1}s: {} frames; per frame: encoders {:.1}; strict: merges {:.1}, loads saved {:.1} ({:.2} MB), stores saved {:.1} ({:.2} MB); \
                 relaxed: merges {:.1} ({:.1} past commits or buffer updates), loads saved {:.1} ({:.2} MB), stores saved {:.1} ({:.2} MB); \
                 strict stops: conflict {:.1}, barrier {:.1}, window {:.1}; overflowed {}",
                dt.as_secs_f64(),
                ib.frames,
                per(ib.encoders),
                per(ib.merges),
                per(ib.loads),
                mbn(ib.load_bytes),
                per(ib.stores),
                mbn(ib.store_bytes),
                per(xb.merges),
                per(xb.relaxed_only),
                per(xb.loads),
                mbn(xb.load_bytes),
                per(xb.stores),
                mbn(xb.store_bytes),
                per(ib.stop_conflict),
                per(ib.stop_barrier),
                per(ib.stop_window),
                ib.overflowed,
            );
        }
        let u = t.er1_unmerged;
        if t.er1_kept + t.er1_conflict + t.er1_opaque + t.er1_by_parent + u.iter().sum::<u64>() > 0
        {
            let pf = |n: u64| n as f64 / f;
            eprintln!(
                "vmmate-gpu tbdr er1 per frame: uav kept {:.1} split {:.1} (conflict {:.1}, opaque {:.1}); merged by texture {:.1}; \
                 unmerged on the same textures: other views {:.1}, commit {:.1}, uav {:.1}, ended {:.1}, clear {:.1}",
                pf(t.er1_kept),
                pf(t.er1_conflict + t.er1_opaque),
                pf(t.er1_conflict),
                pf(t.er1_opaque),
                pf(t.er1_by_parent),
                pf(u[0]),
                pf(u[1]),
                pf(u[2]),
                pf(u[3]),
                pf(u[4]),
            );
        }
        if t.er2.iter().sum::<u64>() > 0 {
            let pf = |n: u64| n as f64 / f;
            eprintln!(
                "vmmate-gpu tbdr er2 per frame: hoisted placed {:.1}, after heap draws {:.1}; \
                 refused for bytes {:.1}, for heaps {:.1}; tess pre-passes reading their attachment {:.1}; mid-pass commits {:.1}",
                pf(t.er2[0]),
                pf(t.er2[1]),
                pf(t.er2[2]),
                pf(t.er2[3]),
                pf(t.er2[4]),
                pf(t.er2[5]),
            );
        }
        if self.lazy_depth.enabled() {
            let ls = self.lazy_depth.stats();
            if ls.created > 0 {
                let u = ls.upgraded;
                eprintln!(
                    "vmmate-gpu tbdr lazy depth: created {}, active {}, stencil clears elided {}, upgraded {} (srv {}, draw {}, upload {}, copy {}, resolve {}, share {}, n12 {})",
                    ls.created,
                    self.lazy_depth.active_len(),
                    ls.stencil_clears_elided,
                    ls.total_upgraded(),
                    u[lazydepth::UpgradeReason::StencilSrv as usize],
                    u[lazydepth::UpgradeReason::StencilDraw as usize],
                    u[lazydepth::UpgradeReason::Upload as usize],
                    u[lazydepth::UpgradeReason::Copy as usize],
                    u[lazydepth::UpgradeReason::Resolve as usize],
                    u[lazydepth::UpgradeReason::Share as usize],
                    u[lazydepth::UpgradeReason::N12 as usize],
                );
            }
        }
        if self.spec.mode.observes() {
            let s = std::mem::take(&mut self.spec_t);
            if self.spec_n12_off {
                eprintln!(
                    "vmmate-gpu tbdr spec {:?}: off (native D3D12 lists active)",
                    self.spec.mode,
                );
            } else {
                eprintln!(
                    "vmmate-gpu tbdr spec {:?}: per frame: stores avoided {:.1} ({:.2} MB saved), hits {:.1}, misses {:.2}, revived {:.1}; \
                     dead stores {:.1} ({:.2} MB, of {:.2} MB stored); transients {} ({:.2} MB), memoryless attachments {:.1}; misses total {}{}",
                    self.spec.mode,
                    s.spec_stores as f64 / f,
                    mb(s.spec_bytes),
                    s.hits as f64 / f,
                    s.misses as f64 / f,
                    s.revived as f64 / f,
                    s.dead_stores as f64 / f,
                    mb(s.dead_bytes),
                    mb(t.store_bytes - t.saved_store_bytes),
                    s.transients,
                    s.transient_bytes as f64 / (1 << 20) as f64,
                    s.memoryless as f64 / f,
                    s.misses,
                    if self.spec.disabled() {
                        " (speculation off: too many misses)"
                    } else {
                        ""
                    },
                );
                self.spec_t.transients = s.transients;
                self.spec_t.transient_bytes = s.transient_bytes;
                self.census_report(f);
            }
        }
    }

    /// The census lines (`tbdrspec::SigUse`): per pass shape (signatures of the same shape,
    /// e.g. rotating back buffers, summed), the most traffic first. A store's fate lands in
    /// the window of its next use, so read + overwritten can differ from stored by a frame;
    /// stores the policy does not track (a texture past its view cap, forgotten textures) never
    /// get a fate. A signature is its attachment textures, so its label is the first pass on
    /// them (a later pass on the same textures with other load actions counts under it), and
    /// one whose label was dropped at the cap prints as "?".
    fn census_report(&mut self, frames: f64) {
        let census = self.spec.take_census();
        let mut by: HashMap<&str, tbdrspec::SigUse> = HashMap::new();
        for (sig, u) in &census {
            let shape = self.census_shapes.get(sig).map_or("?", String::as_str);
            let e = by.entry(shape).or_default();
            e.attaches += u.attaches;
            e.loaded_bytes += u.loaded_bytes;
            e.stored_bytes += u.stored_bytes;
            e.read_bytes += u.read_bytes;
            e.dead_bytes += u.dead_bytes;
            e.exact_bytes += u.exact_bytes;
            e.spec_bytes += u.spec_bytes;
        }
        let mut rows: Vec<(&str, tbdrspec::SigUse)> = by.into_iter().collect();
        rows.sort_by(|a, b| {
            (b.1.loaded_bytes + b.1.stored_bytes)
                .cmp(&(a.1.loaded_bytes + a.1.stored_bytes))
                .then_with(|| a.0.cmp(b.0))
        });
        let mb = |b: u64| b as f64 / frames / (1 << 20) as f64;
        for (shape, u) in rows.iter().take(CENSUS_ROWS) {
            eprintln!(
                "vmmate-gpu tbdr census {shape} | per frame: attachments {:.1}, loads {:.2} MB, stores {:.2} MB; next use: read {:.2} MB, overwritten {:.2} MB (stored dead {:.2}, not stored: exact {:.2}, predicted {:.2})",
                u.attaches as f64 / frames,
                mb(u.loaded_bytes),
                mb(u.stored_bytes),
                mb(u.read_bytes),
                mb(u.dead_bytes + u.exact_bytes + u.spec_bytes),
                mb(u.dead_bytes),
                mb(u.exact_bytes),
                mb(u.spec_bytes),
            );
        }
        if self.census_shapes.len() >= tbdrspec::MAX_CENSUS {
            self.census_shapes.clear();
        }
    }
}

/// Census lines per report ([`Tbdr::census_report`]).
const CENSUS_ROWS: usize = 16;

/// What makes an attachment's contents dead ([`Tbdr::kill`]).
#[derive(Clone, Copy)]
pub(crate) enum Kill<'a> {
    /// A whole-view clear or full overwrite of this view (these layers).
    View(&'a Arc<Texture>, Layers),
    Discard(&'a Discarded),
}

// ------------------------------------------------------------ executor hooks

use crate::compute::UavTarget;
use crate::{Executor, Object, Pass};
use vmmate_gpucmd::Cmd;
use vmmate_gpucmd::cmd::ViewKind;

/// The pass graph's load kind of a load action.
fn pg_load<T>(l: &Load<T>) -> LoadKind {
    match l {
        Load::Load => LoadKind::Load,
        Load::Clear(_) => LoadKind::Clear,
        Load::DontCare => LoadKind::DontCare,
    }
}

/// A load action without its clear value.
fn kind<T>(l: &Load<T>) -> Load<()> {
    match l {
        Load::Load => Load::Load,
        Load::Clear(_) => Load::Clear(()),
        Load::DontCare => Load::DontCare,
    }
}

/// The aspect bitmask read by an SRV or UAV of `parent` viewed as `view` (`VMMATE_TBDR_ASPECT=1`).
///
/// Checks `parent` first so a colour texture can never map to a depth/stencil mask; for depth
/// parents, Metal's `X32Stencil8` views read only stencil, depth formats sample depth only, and
/// anything unexpected falls back to `ASPECT_ALL`.
fn aspect_mask_for_formats(
    parent: vmmate_metal::PixelFormat,
    view: vmmate_metal::PixelFormat,
) -> u8 {
    if !parent.is_depth() {
        tbdrspec::ASPECT_COLOR
    } else if view == vmmate_metal::PixelFormat::X32Stencil8 {
        tbdrspec::ASPECT_STENCIL
    } else if view.is_depth() {
        tbdrspec::ASPECT_DEPTH
    } else {
        tbdrspec::ASPECT_ALL
    }
}

/// The aspect bitmask read by an SRV or UAV `View` (`VMMATE_TBDR_ASPECT=1`).
fn view_aspects(v: &crate::View) -> u8 {
    aspect_mask_for_formats(v.parent.format(), v.texture.format())
}

impl Executor {
    /// The texture behind view, UAV or texture `id` (None: a buffer or nothing).
    pub(crate) fn parent_of(&self, id: u32) -> Option<&Arc<Texture>> {
        self.parent_and_aspects(id).map(|(p, _)| p)
    }

    /// The texture behind view, UAV or texture `id` and the aspect mask it reads.
    fn parent_and_aspects(&self, id: u32) -> Option<(&Arc<Texture>, u8)> {
        Some(match self.objects.get(&id)? {
            Object::View(v) => (&v.parent, view_aspects(v)),
            Object::Texture(t, _) => (t, tbdrspec::ASPECT_ALL),
            Object::Uav(u) => match &u.target {
                UavTarget::Texture(v) => (&v.parent, view_aspects(v)),
                UavTarget::Buffer { .. } => return None,
            },
            _ => return None,
        })
    }

    /// Records the compute stage's bindings (`Tbdr::cs_srvs`, `cs_uavs`): shader
    /// resources (`uav` false) or UAVs `start..` set to `views`.
    pub(crate) fn track_compute(&mut self, uav: bool, start: u32, views: &[u32]) {
        let parents: Vec<Option<(Arc<Texture>, u8)>> = views
            .iter()
            .map(|&v| self.parent_and_aspects(v).map(|(p, a)| (p.clone(), a)))
            .collect();
        let slots = if uav {
            &mut self.tbdr.cs_uavs
        } else {
            &mut self.tbdr.cs_srvs
        };
        let end = start as usize + parents.len();
        if slots.len() < end {
            slots.resize(end, None);
        }
        for (i, p) in parents.into_iter().enumerate() {
            slots[start as usize + i] = p;
        }
    }

    /// Records the pixel stage's UAVs `start..` set to `views` (`Tbdr::ps_uavs`); a hinted
    /// resolve of the open pass into one of them is given up, as for a bound shader
    /// resource ([`Self::note_srv_bound`]).
    pub(crate) fn track_pixel_uavs(&mut self, start: u32, views: &[u32]) {
        let parents: Vec<Option<Arc<Texture>>> =
            views.iter().map(|&v| self.parent_of(v).cloned()).collect();
        for p in parents.iter().flatten() {
            self.note_bound_texture(p);
        }
        if parents.iter().any(Option::is_some) {
            if self.tbdr.cover_on() && self.pass.as_ref().is_some_and(|p| !p.opened) {
                self.tbdr.queue_pg_opaque();
            } else {
                self.tbdr.pg_opaque();
            }
        }
        let slots = &mut self.tbdr.ps_uavs;
        let end = start as usize + parents.len();
        if slots.len() < end {
            slots.resize(end, None);
        }
        for (i, p) in parents.into_iter().enumerate() {
            slots[start as usize + i] = p;
        }
    }

    /// Whether texture or view `id` is (a view of) the texture of a held clear.
    fn held_clear_of(&self, id: u32) -> bool {
        let parent = match self.objects.get(&id) {
            Some(Object::View(v)) => &v.parent,
            Some(Object::Texture(t, _)) => t,
            Some(Object::Uav(u)) => match &u.target {
                UavTarget::Texture(v) => &v.parent,
                UavTarget::Buffer { .. } => return false,
            },
            _ => return false,
        };
        self.held_clears
            .iter()
            .any(|c| Arc::ptr_eq(&c.parent, parent))
    }

    /// Whether a held clear is of a placed texture (D3D12 placed resources alias other
    /// resources of their heap): such clears never sink past GPU work (a pass, dispatch
    /// or copy on an alias, which parent matching cannot see, would be overwritten), as
    /// `upload_blit` never hoists uploads into them.
    pub(crate) fn held_placed(&self) -> bool {
        self.held_clears.iter().any(|c| c.parent.is_placed())
    }

    /// Whether a held clear is of a sparse/tiled texture (whose tiles may alias).
    pub(crate) fn held_sparse(&self) -> bool {
        self.held_clears.iter().any(|c| c.parent.is_sparse())
    }

    /// Whether texture or view `id` backs a placed or sparse (potentially aliasing) texture.
    fn is_aliasing(&self, id: u32) -> bool {
        self.parent_of(id)
            .is_some_and(|t| t.is_placed() || t.is_sparse())
    }

    /// Whether the open render pass attaches `parent` as any colour or depth/stencil target.
    pub(crate) fn pass_attaches(&self, parent: &Arc<Texture>) -> bool {
        self.pass.as_ref().is_some_and(|p| {
            p.parents[..p.count]
                .iter()
                .chain(std::iter::once(&p.depth_parent))
                .flatten()
                .any(|a| Arc::ptr_eq(a, parent))
        })
    }

    /// Whether a graphics draw could observe any held clear (aliasing held clear, bindless
    /// resource descriptor heap bound on a graphics stage, or a held clear's parent texture
    /// currently bound as any graphics SRV or pixel UAV).
    fn held_clear_bound_in_graphics(&self) -> bool {
        if self.held_placed() || self.held_sparse() || self.heaps.any_graphics_bound() {
            return true;
        }
        for stage in 0..crate::bind::STAGES {
            for slot in crate::bind::bits128(self.bind.srv_bound[stage]) {
                if let Some(p) = &self.bind.srv_parents[stage][slot]
                    && self.held_clears.iter().any(|c| Arc::ptr_eq(&c.parent, p))
                {
                    return true;
                }
            }
        }
        self.tbdr
            .ps_uavs
            .iter()
            .flatten()
            .any(|p| self.held_clears.iter().any(|c| Arc::ptr_eq(&c.parent, p)))
    }

    /// Clear sinking: whether the held clears may stay held past `cmd`, a command that
    /// does not reference their textures (they run after it instead of before: the two
    /// touch different textures). Under `persist_pass`, bindings may already reference a
    /// cleared texture from earlier in the pass or a previous pass, so draws check
    /// [`Self::held_clear_bound_in_graphics`]. Unknown commands default to false (flush).
    pub(crate) fn clears_may_pass(&self, cmd: &Cmd<'_>) -> bool {
        if !self.tbdr.on() || self.tbdr.clears_pinned || self.dumping() {
            return false;
        }
        match cmd {
            Cmd::SetState { .. }
            | Cmd::SetDynamic { .. }
            | Cmd::SetVertexBuffers { .. }
            | Cmd::SetIndexBuffer { .. }
            | Cmd::SetConstantBuffer { .. }
            | Cmd::SetConstantBytes { .. }
            | Cmd::SetSamplers { .. }
            | Cmd::SetViewports { .. }
            | Cmd::SetScissors { .. } => true,
            Cmd::EndPass => !self.held_placed() && !self.held_sparse(),
            // GPU work: may read a persisted/already-bound SRV or UAV, or alias a placed/sparse
            // texture.
            Cmd::Draw { .. } | Cmd::DrawIndexed { .. } => !self.held_clear_bound_in_graphics(),
            Cmd::SetShaderResources { views, .. } => views.iter().all(|v| !self.held_clear_of(v)),
            // SINK (`VMMATE_CLEAR_SINK_UPD`, default on): an upload into another texture
            // (buffer updates pass earlier); not past aliasing (placed, sparse) textures
            Cmd::UpdateSubresource { id, .. } => {
                sink_updates()
                    && !self.held_placed()
                    && !self.held_sparse()
                    && !self.held_clear_of(*id)
                    && self
                        .parent_of(*id)
                        .is_some_and(|t| !t.is_placed() && !t.is_sparse())
            }
            _ => false,
        }
    }

    /// [`Self::clears_may_pass`] for the pass-state Ext commands (pixel UAVs, the
    /// geometry shader). Unknown commands default to false (flush).
    pub(crate) fn ext_clears_may_pass(&self, cmd: &vmmate_gpucmd::Ext<'_>) -> bool {
        use vmmate_gpucmd::Ext;
        if !self.tbdr.on() || self.tbdr.clears_pinned || self.dumping() {
            return false;
        }
        match cmd {
            Ext::SetUnorderedAccessViews {
                stage: vmmate_gpucmd::cmd::ShaderStage::Pixel,
                views,
                ..
            } => views.iter().all(|v| !self.held_clear_of(v)),
            Ext::SetGeometryShader { .. }
            | Ext::SetTessShaders { .. }
            | Ext::SetComputeShader { .. } => true,
            Ext::CopyStructureCount { .. } => !self.held_placed() && !self.held_sparse(),
            // as a direct draw (its validation kernel reads buffers only)
            Ext::DrawIndirect { .. } | Ext::DrawIndexedIndirect { .. } | Ext::DrawAuto => {
                !self.held_clear_bound_in_graphics()
            }
            // (the gate of the indirect command after it: a buffer read)
            Ext::IndirectCount { .. } => !self.held_placed() && !self.held_sparse(),
            // a call's header and end, a buffer range: no GPU work of their own (the call's
            // fill runs at its first command, which decides for itself)
            Ext::IndirectCall { .. } | Ext::IndirectCallEnd | Ext::BufferVa { .. } => true,
            // A copy between resources none of which is a held clear's texture (D3D12
            // apps copy their per-frame buffers between passes: Godot's shadow atlas
            // clear was encoded on its own, then loaded, d3d12-perf2).
            Ext::CopyResource { dst, src } | Ext::CopySubresourceRegion { dst, src, .. } => {
                !self.held_placed()
                    && !self.held_sparse()
                    && !self.held_clear_of(*dst)
                    && !self.held_clear_of(*src)
                    && !self.is_aliasing(*dst)
                    && !self.is_aliasing(*src)
            }
            Ext::CopyBufferToTexture { dst, src, .. } => {
                !self.held_placed()
                    && !self.held_sparse()
                    && !self.held_clear_of(*dst)
                    && !self.held_clear_of(*src)
                    && !self.is_aliasing(*dst)
                    && !self.is_aliasing(*src)
            }
            Ext::SetUnorderedAccessViews { views, .. } => {
                views.iter().all(|v| !self.held_clear_of(v))
            }
            Ext::ClearUnorderedAccessView { view, .. } => {
                !self.held_placed()
                    && !self.held_sparse()
                    && !self.held_clear_of(*view)
                    && !self.is_aliasing(*view)
            }
            // as a draw (an indirect grid is a buffer read)
            Ext::DispatchMesh { .. } => !self.held_clear_bound_in_graphics(),
            Ext::Dispatch { .. } | Ext::DispatchIndirect { .. } => {
                !self.held_placed()
                    && !self.held_sparse()
                    && !self.heaps.any_compute_bound()
                    && self
                        .tbdr
                        .cs_srvs
                        .iter()
                        .chain(self.tbdr.cs_uavs.iter())
                        .flatten()
                        .all(|(p, _)| !self.held_clears.iter().any(|c| Arc::ptr_eq(&c.parent, p)))
            }
            _ => false,
        }
    }

    /// Conservative TBDR/TB2 cleanup after Metal failed to open a render encoder whose
    /// [`Tbdr::opened`] + [`Executor::spec_attach`] already ran:
    /// - closes TBDR open state (`other_encoder` clears `open`, `enc_live`, emits `Barrier::Encoder`)
    /// - clears `pending_resolves` and `pass_hint` (falling back to plain `ResolveSubresource`)
    /// - pessimizes TB2 for every attached parent (`abort_parent` pins, clears pending/transient/
    ///   streaks) and drops any pending purge (`spec_resident`) so no prediction or memoryless
    ///   stand-in can ever discard contents.
    pub(crate) fn abort_failed_pass_tbdr(
        &mut self,
        parents: &[Option<Arc<Texture>>],
        depth_parent: Option<&Arc<Texture>>,
    ) {
        self.tbdr.other_encoder();
        self.tbdr.pending_resolves.clear();
        self.tbdr.pass_hint = None;
        if let Some(r) = self.tbdr.report.as_mut() {
            r.t.encoders = r.t.encoders.saturating_sub(1);
            if let Some(tr) = r.trace.as_mut()
                && tr.last().is_some_and(|l| l.encoder)
            {
                tr.pop();
            }
        }
        for p in parents.iter().flatten().chain(depth_parent) {
            let id = spec_id(p);
            self.tbdr.spec.abort_parent(id);
            self.tbdr.spec_resident(id);
        }
    }

    /// Before opening a deferred encoder for `pass`: resolve textures for its
    /// multisampled colour attachments that were resolved somewhere recently
    /// ([`Tbdr::pending_resolves`]).
    pub(crate) fn plan_resolves(
        &mut self,
        targets: &[Option<Arc<Texture>>],
        parents: &[Option<Arc<Texture>>],
        layers: &[Layers],
        depth_parent: Option<&Arc<Texture>>,
    ) {
        self.tbdr.pending_resolves.clear();
        let hint = self.tbdr.pass_hint.take();
        if !self.tbdr.on() {
            return;
        }
        // The hinted resolve target, if this pass may resolve into it: not attached by
        // the pass itself (Metal forbids it), and no held clear or discard of it (its
        // later encoding would land after the resolve; D3D orders it before).
        let hint = hint.filter(|h| {
            let bound_as_srv = (0..crate::bind::STAGES).any(|stage| {
                crate::bind::bits128(self.bind.srv_bound[stage]).any(|slot| {
                    self.bind.srv_parents[stage][slot]
                        .as_ref()
                        .is_some_and(|p| Arc::ptr_eq(p, &h.dst))
                })
            });
            !parents.iter().flatten().any(|p| Arc::ptr_eq(p, &h.dst))
                && !depth_parent.is_some_and(|p| Arc::ptr_eq(p, &h.dst))
                && !bound_as_srv
                && !self
                    .tbdr
                    .ps_uavs
                    .iter()
                    .flatten()
                    .any(|p| Arc::ptr_eq(p, &h.dst))
                && !self
                    .held_clears
                    .iter()
                    .any(|c| Arc::ptr_eq(&c.parent, &h.dst))
                && !self
                    .tbdr
                    .held_discards
                    .iter()
                    .any(|d| Arc::ptr_eq(&d.parent, &h.dst))
        });
        let tb = &mut self.tbdr;
        if tb.resolve_hist.is_empty() && hint.is_none() {
            return;
        }
        let sig = pass_sig(parents.iter().map(Option::as_ref), depth_parent);
        let mut skips = 0;
        for i in 0..targets.len() {
            let (Some(t), Some(p)) = (&targets[i], &parents[i]) else {
                continue;
            };
            if t.samples() < 2 || layers[i].count != 1 {
                continue;
            }
            if let Some(h) = &hint
                && Arc::ptr_eq(p, &h.src)
                && p.slices() == 1
                && h.dst.format() == t.format()
                && h.dst.level_size(h.level) == (t.width(), t.height())
                && !tb.pending_resolves.iter().any(|r| r.direct)
            {
                tb.pending_resolves.push(PendingResolve {
                    slot: i,
                    target: h.dst.clone(),
                    level: h.level,
                    slice: h.slice,
                    direct: true,
                    sampled: false,
                });
                continue;
            }
            let Some(h) = tb
                .resolve_hist
                .iter_mut()
                .find(|h| std::ptr::eq(h.src.as_ptr(), Arc::as_ptr(p)))
            else {
                continue;
            };
            h.last_sig = Some(sig);
            if h.scratch.format() != t.format()
                || (h.scratch.width(), h.scratch.height()) != (t.width(), t.height())
            {
                continue;
            }
            if h.predicted.is_some_and(|w| w != sig) {
                skips += 1; // another pass resolves it (ResolveHist::predicted)
                continue;
            }
            tb.pending_resolves.push(PendingResolve {
                slot: i,
                target: h.scratch.clone(),
                level: 0,
                slice: 0,
                direct: false,
                sampled: false,
            });
        }
        self.stats.resolve_skips += skips;
    }

    /// `ResolveSubresource` (ids, D3D11 subresource, format) done by the lingering
    /// encoder ([`Self::inpass_resolve`]; also remembers it). False: execute it as usual.
    pub(crate) fn resolve_fits(&mut self, dst: u32, dst_sub: u32, src: u32, format: u32) -> bool {
        if !self.tbdr.on() {
            return false;
        }
        let (Ok((d, _)), Ok((s, _))) = (self.texture(0, dst), self.texture(0, src)) else {
            return false;
        };
        // depth resolves (D3D9's RESZ, 0-1 a frame) run as their own pass: the tile resolve
        // history keeps colour scratches only
        if s.samples() < 2
            || d.samples() != 1
            || s.format() != d.format()
            || s.format().is_depth()
            || crate::formats::pixel_format(format).is_some_and(|f| f != s.format())
        {
            return false;
        }
        let Ok(target) = crate::exec::subresource_of(0, &d, dst_sub) else {
            return false;
        };
        self.inpass_resolve(&s, &d, target)
    }

    /// `ResolveSubresource` of `src` into `dst` at (level, slice). Remembered for later
    /// passes (they resolve `src` into a scratch texture as they end); when the lingering
    /// encoder is such a pass, it ends and the scratch is copied to `dst` (a single-sample
    /// copy instead of reloading every sample). True if done that way.
    pub(crate) fn inpass_resolve(
        &mut self,
        src: &Arc<Texture>,
        dst: &Arc<Texture>,
        (level, slice): (u32, u32),
    ) -> bool {
        if !self.tbdr.on() {
            return false;
        }
        if let Some(done) = self.hinted_resolve(src, dst, (level, slice)) {
            return done;
        }
        let h = &mut self.tbdr.resolve_hist;
        h.retain(|e| e.src.strong_count() > 0);
        if let Some(e) = h
            .iter_mut()
            .find(|e| std::ptr::eq(e.src.as_ptr(), Arc::as_ptr(src)))
        {
            // the pass that attached `src` last is the one to resolve it next time
            if e.last_sig.is_some() {
                e.predicted = e.last_sig;
            }
        } else {
            if h.len() >= 8 {
                h.remove(0);
            }
            let desc = vmmate_metal::TextureDesc {
                ty: vmmate_metal::TextureType::D2,
                format: src.format(),
                width: src.width(),
                height: src.height(),
                depth: 1,
                levels: 1,
                slices: 1,
                samples: 1,
                usage: vmmate_metal::TextureUsage::RENDER_TARGET
                    | vmmate_metal::TextureUsage::SHADER_READ,
                storage: vmmate_metal::StorageMode::Private,
                cpu_optimized: false,
            };
            if let Ok(t) = self.device.new_texture(&desc) {
                self.tbdr.resolve_hist.push(ResolveHist {
                    src: Arc::downgrade(src),
                    scratch: Arc::new(t),
                    last_sig: None,
                    predicted: None,
                });
            }
            return false;
        }
        if !self.lingering() || !self.held_clears.is_empty() {
            return false;
        }
        let Some(o) = self.tbdr.open.as_ref() else {
            return false;
        };
        let slot = o.colors.iter().find_map(|(i, a)| {
            (Arc::ptr_eq(&a.parent, src) && a.layers == Layers::SINGLE).then_some((*i, a.bytes))
        });
        let Some((i, bytes)) = slot else {
            return false;
        };
        let Some(scratch) = o
            .resolvable
            .iter()
            .find_map(|r| (r.slot == i && !r.direct).then(|| r.target.clone()))
        else {
            return false;
        };
        if !self
            .cb
            .as_mut()
            .and_then(|cb| cb.render_encoder())
            .is_some_and(|e| e.resolvable(i))
        {
            return false;
        }
        if dst.level_size(level) != (scratch.width(), scratch.height()) {
            return false;
        }
        self.note_break(BreakCause::Resolve);
        self.end_encoder();
        let whole = ((0, 0, 0), (scratch.width(), scratch.height(), 1));
        if self
            .command_buffer()
            .blit()
            .copy_texture(&scratch, (0, 0), whole, dst, (level, slice), (0, 0, 0))
            .is_err()
        {
            // never: same format, size checked; fall back to the plain resolve
            return false;
        }
        self.bind.encoder_changed();
        self.stats.inpass_resolves += 1;
        if let Some(t) = self.tbdr.t() {
            t.inpass_resolves += 1;
            t.saved_load_bytes += bytes;
        }
        if let Some(tr) = self.tbdr.trace()
            && let Some(l) = tr.last_mut()
        {
            l.text.push_str(&format!(" [c{i} resolved in pass]"));
        }
        true
    }

    /// `Ext::ResolveHint` taken at a `BeginPass`: the textures, checked (None: no hint, or
    /// one this executor cannot use).
    pub(crate) fn take_resolve_hint(&mut self) -> Option<PassHint> {
        let (src, dst, dst_sub) = self.tbdr.hint.take()?;
        if !self.tbdr.on() || self.dumping() {
            return None;
        }
        // diagnostics: the first hint this executor cannot use, once
        let refuse = |why: &str| {
            static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!("winemagic gpu: resolve hint not used: {why}");
            }
        };
        let (Ok((s, _)), Ok((d, _))) = (self.texture(0, src), self.texture(0, dst)) else {
            refuse("unknown texture");
            return None;
        };
        if s.samples() < 2 || d.samples() != 1 || s.format() != d.format() || Arc::ptr_eq(&s, &d) {
            refuse(&format!(
                "samples {} -> {}, formats {:?} -> {:?}",
                s.samples(),
                d.samples(),
                s.format(),
                d.format()
            ));
            return None;
        }
        let Ok((level, slice)) = crate::exec::subresource_of(0, &d, dst_sub) else {
            refuse("destination subresource");
            return None;
        };
        if d.level_size(level) != (s.width(), s.height()) {
            refuse("sizes differ");
        }
        (d.level_size(level) == (s.width(), s.height())).then_some(PassHint {
            src: s,
            dst: d,
            level,
            slice,
        })
    }

    /// A shader resource view `id` is bound in the open pass: a hinted resolve into its
    /// texture is given up (the pass's tiles could sample texels already resolved).
    pub(crate) fn note_srv_bound(&mut self, id: u32) {
        let Some(Object::View(v)) = self.objects.get(&id) else {
            return;
        };
        let parent = v.parent.clone();
        self.note_bound_texture(&parent);
    }

    /// The pass graph's view of SetShaderResources on render stage `stage` (`views` from
    /// slot `start`).
    pub(crate) fn pg_srvs(&mut self, stage: usize, start: u32, views: &[u32]) {
        for (i, &v) in views.iter().enumerate() {
            let p = if v == 0 {
                None
            } else {
                self.parent_of(v).map(spec_id)
            };
            let Some(slot) = u32::try_from(i).ok().and_then(|i| start.checked_add(i)) else {
                break;
            };
            if let Some(g) = self.tbdr.pg() {
                g.srv(stage as u8, slot, p);
            }
        }
    }

    /// `parent` is bound to the open pass (a shader resource or pixel UAV): a hinted
    /// resolve into it is given up.
    pub(crate) fn note_bound_texture(&mut self, parent: &Arc<Texture>) {
        if let Some(o) = self.tbdr.open.as_mut() {
            for r in o.resolvable.iter_mut().filter(|r| r.direct) {
                if Arc::ptr_eq(&r.target, parent) {
                    r.sampled = true;
                }
            }
        }
        // Check `pass_hint` independently of `tbdr.open` because `end_encoder()` keeps
        // the prior pass's stale `OpenEnc` until `open_pass()` replaces it (RP2 H1).
        if self.tbdr.cover_on()
            && self.pass.as_ref().is_some_and(|p| !p.opened)
            && self
                .tbdr
                .pass_hint
                .as_ref()
                .is_some_and(|h| Arc::ptr_eq(&h.dst, parent))
        {
            self.tbdr.pass_hint = None;
        }
    }

    /// `ResolveSubresource` of `src` into `dst` at (level, slice) when the open encoder
    /// resolves `src` straight into a hinted target: Some(true) if that target is this
    /// one (the encoder ends: no copy), Some(false) if the lingering pass cannot do it.
    /// None: no hinted resolve of `src` is open (the scratch path decides). A hinted
    /// resolve into another target is turned off (never: the producer hints only the
    /// resolve that follows).
    fn hinted_resolve(
        &mut self,
        src: &Arc<Texture>,
        dst: &Arc<Texture>,
        (level, slice): (u32, u32),
    ) -> Option<bool> {
        if !self.lingering() {
            return None;
        }
        let o = self.tbdr.open.as_ref()?;
        let (i, r) = o.colors.iter().find_map(|(i, a)| {
            if !Arc::ptr_eq(&a.parent, src) || a.layers != Layers::SINGLE {
                return None;
            }
            o.resolvable
                .iter()
                .find(|r| r.slot == *i && r.direct)
                .map(|r| (*i, r.clone()))
        })?;
        let bytes = o
            .colors
            .iter()
            .find(|(j, _)| *j == i)
            .map_or(0, |(_, a)| a.bytes);
        let enc = self.cb.as_mut().and_then(|cb| cb.render_encoder());
        let Some(enc) = enc.filter(|e| e.resolvable(i)) else {
            return Some(false);
        };
        if !Arc::ptr_eq(&r.target, dst)
            || (r.level, r.slice) != (level, slice)
            || r.sampled
            || !self.held_clears.is_empty()
        {
            // the plain path resolves (the direct resolve stays off: it is turned on
            // only here, right before the encoder ends)
            return Some(false);
        }
        enc.set_resolve(i, true);
        self.note_break(BreakCause::Resolve);
        self.end_encoder();
        self.bind.encoder_changed();
        self.stats.inpass_resolves += 1;
        self.stats.hinted_resolves += 1;
        if let Some(t) = self.tbdr.t() {
            t.inpass_resolves += 1;
            t.saved_load_bytes += bytes;
        }
        if let Some(tr) = self.tbdr.trace()
            && let Some(l) = tr.last_mut()
        {
            l.text
                .push_str(&format!(" [c{i} resolved into the target]"));
        }
        Some(true)
    }

    /// At a `BeginPass` (after folding): encodes the held clears of textures `pass`
    /// attaches (all of them unless clears may sink, [`Self::clears_may_pass`]); the
    /// others stay held.
    pub(crate) fn flush_clears_for(&mut self, pass: &Pass) {
        if !self.tbdr.on()
            || self.tbdr.clears_pinned
            || self.dumping()
            || self.held_placed()
            || self.held_sparse()
        {
            self.flush_clears_with(FlushClass::Pass);
            return;
        }
        let attached = |p: &Arc<Texture>| {
            pass.parents[..pass.count]
                .iter()
                .chain(std::iter::once(&pass.depth_parent))
                .flatten()
                .any(|a| Arc::ptr_eq(a, p))
        };
        let (now, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut self.held_clears)
            .into_iter()
            .partition(|c| attached(&c.parent));
        self.held_clears = now;
        self.flush_clears_with(FlushClass::Pass);
        self.held_clears = keep;
    }

    /// Whether the open render encoder is the last pass's, lingering after its EndPass
    /// with nothing encoded since (`passes`).
    fn lingering(&self) -> bool {
        self.linger && self.pass.is_none() && self.cb.as_ref().is_some_and(|cb| cb.in_render_pass())
    }

    /// [`Tbdr::kill`] on the lingering encoder (nothing when no encoder lingers).
    pub(crate) fn kill_lingering(&mut self, what: Kill<'_>, aspects: (bool, bool, bool)) {
        if !self.tbdr.on() || !self.lingering() {
            return;
        }
        if let Some(e) = self.cb.as_mut().and_then(|cb| cb.render_encoder()) {
            self.stats.store_skips += self.tbdr.kill(e, what, aspects);
        }
    }

    /// At a `BeginPass` whose previous pass's encoder lingered and is still open
    /// (`self.pass` None): the attachments `pass` clears or does not load, over the whole
    /// view, are dead in that encoder.
    pub(crate) fn kill_by_pass(&mut self, pass: &Pass) {
        if !self.tbdr.on() {
            return;
        }
        let Some(e) = self.cb.as_mut().and_then(|cb| cb.render_encoder()) else {
            return;
        };
        let whole = |t: &Texture| (t.width(), t.height()) == (pass.width, pass.height);
        let overwrites = |l: Load<()>| !matches!(l, Load::Load);
        for i in 0..pass.count {
            let Some(t) = &pass.targets[i] else { continue };
            if overwrites(kind(&pass.loads[i])) && whole(t) {
                self.stats.store_skips +=
                    self.tbdr
                        .kill(e, Kill::View(t, pass.layers[i]), (true, false, false));
            }
        }
        if let Some(t) = &pass.depth
            && whole(t)
        {
            let d = overwrites(kind(&pass.depth_load));
            let s = t.format().has_stencil() && overwrites(kind(&pass.stencil_load));
            if d || s {
                self.stats.store_skips +=
                    self.tbdr
                        .kill(e, Kill::View(t, pass.depth_layers), (false, d, s));
            }
        }
    }

    /// Held discards reach `pass`: its attachments that would load discarded contents
    /// load nothing instead. The discards are used up.
    pub(crate) fn discard_loads(&mut self, pass: &mut Pass) {
        let held = std::mem::take(&mut self.tbdr.held_discards);
        if !self.tbdr.on() {
            return;
        }
        for i in 0..pass.count {
            let (Some(t), Some(p)) = (&pass.targets[i], &pass.parents[i]) else {
                continue;
            };
            if matches!(pass.loads[i], Load::Load)
                && held.iter().any(|d| d.covers(t, p, pass.layers[i]))
            {
                pass.loads[i] = Load::DontCare;
                self.tbdr.note_discard_load();
                self.stats.load_skips += 1;
            }
        }
        if let (Some(t), Some(p)) = (&pass.depth, &pass.depth_parent)
            && held.iter().any(|d| d.covers(t, p, pass.depth_layers))
        {
            if matches!(pass.depth_load, Load::Load) {
                pass.depth_load = Load::DontCare;
                self.tbdr.note_discard_load();
                self.stats.load_skips += 1;
            }
            if matches!(pass.stencil_load, Load::Load) {
                pass.stencil_load = Load::DontCare;
            }
        }
    }

    /// `Ext::Discard` of texture or render-target / depth-stencil view `id`. Unknown ids
    /// and other views are ignored (a discard is only a hint).
    pub(crate) fn discard(&mut self, id: u32) {
        self.tbdr.note_discard();
        if !self.tbdr.on() {
            return;
        }
        let d = match self.objects.get(&id) {
            Some(Object::Texture(t, _)) => Discarded {
                parent: t.clone(),
                view: None,
            },
            Some(Object::View(v))
                if matches!(v.kind, ViewKind::RenderTarget | ViewKind::DepthStencil) =>
            {
                Discarded {
                    parent: v.parent.clone(),
                    view: v.spec.is_some().then(|| (v.texture.clone(), v.layers)),
                }
            }
            _ => return,
        };
        if self.pass.is_some() && self.pass_attaches(&d.parent) {
            return;
        }
        self.note_bound_texture(&d.parent);
        self.kill_lingering(Kill::Discard(&d), (true, true, true));
        self.spec_discarded(&d);
        if self.tbdr.clear_elide.enabled() {
            self.tbdr.clear_elide.bump_epoch();
        }
        self.tbdr.held_discards.push(d);
    }
}

// ------------------------------------------------------------ speculation hooks (TB2)

use vmmate_gpucmd::tbdrspec::{Attach, LoadUse, Read, Use};

/// A memoryless stand-in could not be made (logged once per process).
static STANDIN_REFUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Speculation stopped because native D3D12 lists are active (logged once per process).
static N12_SPEC_OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Native D3D12 activation met active TB2 speculation state (logged once per process).
static N12_SPEC_LATE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Active TB2 speculation state observed when the native D3D12 side stops speculation.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SpecStop {
    pub(crate) open_memoryless: usize,
    pub(crate) open_spec: usize,
    pub(crate) transients: usize,
    pub(crate) purged: usize,
}

impl SpecStop {
    pub(crate) fn any(self) -> bool {
        self.open_memoryless > 0 || self.open_spec > 0 || self.transients > 0 || self.purged > 0
    }
}

fn log_n12_spec_off() {
    if !N12_SPEC_OFF.swap(true, std::sync::atomic::Ordering::Relaxed) {
        eprintln!(
            "vmmate-gpu tbdr spec: off: native D3D12 lists are active and read targets it cannot observe"
        );
    }
}

fn log_n12_spec_late(found: SpecStop) {
    if !N12_SPEC_LATE.swap(true, std::sync::atomic::Ordering::Relaxed) {
        eprintln!(
            "vmmate-gpu tbdr spec: late native activation with active speculation \
             (open memoryless {}, open spec stores {}, transient textures {}, purged textures {})",
            found.open_memoryless, found.open_spec, found.transients, found.purged
        );
    }
}

impl Tbdr {
    /// Makes texture `id` (the policy's) resident again, and drops its pending purges: it
    /// may become transient again later, and an old purge would empty it too early.
    fn spec_resident(&mut self, id: u64) {
        self.purge.retain(|&(p, _)| p != id);
        if let Some(t) = self.spec_live.get(&id).and_then(Weak::upgrade) {
            t.set_purgeable(Purgeable::NonVolatile);
            if self.clear_elide.enabled() {
                self.clear_elide.bump_epoch();
            }
        }
    }

    /// Known textures whose storage is purgeable now.
    pub(crate) fn spec_purged(&self) -> usize {
        self.spec_live
            .values()
            .filter_map(Weak::upgrade)
            .filter(|t| t.purged())
            .count()
    }

    /// After a miss: when it turned speculation off for every texture, the transient ones
    /// become resident again ([`Policy::take_released`]).
    fn spec_released(&mut self, r: Read) {
        if r.disabled_all {
            for id in self.spec.take_released() {
                self.spec_resident(id);
            }
        }
    }

    /// Stops TB2 speculation: makes every tracked transient texture resident again, drops
    /// pending purges, restores any predicted DontCare stores on the open encoder `enc`, and
    /// returns any active speculation state found before stopping.
    pub(crate) fn spec_stop(&mut self, enc: Option<&mut RenderEncoder>) -> SpecStop {
        let mut found = SpecStop::default();
        if let (Some(o), Some(e)) = (self.open.as_mut(), enc.as_deref())
            && o.enc_id == Some(e.identity())
        {
            for (_, a) in o.atts_mut() {
                if a.memoryless {
                    found.open_memoryless += 1;
                } else if a.spec && !a.blind {
                    found.open_spec += 1;
                }
            }
        }
        let ids: Vec<u64> = self.spec_live.keys().copied().collect();
        for id in ids {
            if self
                .spec_live
                .get(&id)
                .and_then(Weak::upgrade)
                .is_some_and(|t| t.purged())
            {
                found.purged += 1;
            }
            if self.spec.keep_resident(id) {
                found.transients += 1;
                self.spec_resident(id);
            }
        }
        self.spec_newly.clear();
        self.purge.clear();
        self.revive_spec(enc);
        found
    }

    /// A new policy in `mode` (transient textures made resident again first).
    pub(crate) fn reset_spec(&mut self, mode: tbdrspec::Mode) {
        for (id, w) in &self.spec_live {
            if self.spec.transient(*id)
                && let Some(t) = w.upgrade()
            {
                t.set_purgeable(Purgeable::NonVolatile);
            }
        }
        self.spec = Policy::new(if self.mode == Mode::Off {
            tbdrspec::Mode::Off
        } else {
            mode
        });
        self.spec.set_aspect_aware(self.spec_aspect);
        self.spec.set_census(self.report.is_some());
        self.prune_live();
        self.purge.clear();
        self.spec_newly.clear();
        self.spec_t = tbdrspec::Stats::default();
        if self.clear_elide.enabled() {
            self.clear_elide.bump_epoch();
        }
        if let Some(o) = self.open.as_mut() {
            for (_, a) in o.atts_mut() {
                a.spec = false;
            }
        }
    }

    /// Switches `VMMATE_TBDR_ASPECT` mode (for tests).
    pub(crate) fn set_spec_aspect(&mut self, on: bool) {
        self.spec_aspect = on;
        self.spec.set_aspect_aware(on);
        if self.clear_elide.enabled() {
            self.clear_elide.bump_epoch();
        }
    }

    /// The speculation counters since the last call.
    pub(crate) fn take_spec_stats(&mut self) -> tbdrspec::Stats {
        let mut t = std::mem::take(&mut self.spec_t);
        let s = self.spec.take_stats();
        t.spec_stores += s.spec_stores;
        t.spec_bytes += s.spec_bytes;
        t.revived += s.revived;
        t.hits += s.hits;
        t.misses += s.misses;
        t.dead_stores += s.dead_stores;
        t.dead_bytes += s.dead_bytes;
        t.memoryless += s.memoryless;
        (t.transients, t.transient_bytes) = (s.transients, s.transient_bytes);
        t
    }

    /// [`Policy::read`] of texture `id` (aspect mask `aspects`), turning its matching predicted
    /// stores in the open encoder `enc` (still the one [`OpenEnc::enc_id`] names) back into stores.
    fn spec_read(
        &mut self,
        mut enc: Option<&mut RenderEncoder>,
        id: u64,
        aspects: u8,
        pin: bool,
    ) -> Read {
        let Tbdr { open, spec, .. } = self;
        spec.read(id, aspects, pin, |key| {
            let (Some(o), Some(e)) = (open.as_mut(), enc.as_deref_mut()) else {
                return false;
            };
            if o.enc_id != Some(e.identity()) {
                return false;
            }
            let mut revived = false;
            for (which, a) in o.atts_mut() {
                if a.key == key && a.spec && !a.memoryless {
                    a.spec = false;
                    a.dead = false;
                    restore(e, which, a);
                    revived = true;
                }
            }
            revived
        })
    }
}

impl Executor {
    /// Stops TB2 speculation when the native D3D12 side activates: releases transient
    /// textures back to resident storage, restores predicted DontCare stores on any open
    /// classic render encoder, and logs/counts if live speculation state was still present at
    /// activation. Leaves `spec.mode` intact so placed textures keep lossless compression.
    pub(crate) fn spec_stop_n12(&mut self) {
        self.tbdr.spec_n12_off = true;
        if self.tbdr.spec.mode.observes() {
            log_n12_spec_off();
        }
        let enc = self.cb.as_mut().and_then(|cb| cb.render_encoder());
        let found = self.tbdr.spec_stop(enc);
        if found.any() {
            log_n12_spec_late(found);
            if let Some(side) = self.n12.as_mut() {
                side.native.note_spec_late(1);
            }
        }
    }

    /// The policy's decisions for the encoder `open_pass` is opening (after [`Tbdr::opened`],
    /// before `open`): the memoryless stand-ins to attach instead of transient attachments
    /// (by colour slot, then depth/stencil).
    pub(crate) fn spec_attach(
        &mut self,
        size: (u32, u32),
    ) -> (
        [Option<Arc<Texture>>; crate::pipeline::COLOR_SLOTS],
        Option<Arc<Texture>>,
    ) {
        let mut subs: [Option<Arc<Texture>>; crate::pipeline::COLOR_SLOTS] = Default::default();
        let mut dsub = None;
        if !self.tbdr.spec.mode.observes() {
            return (subs, dsub);
        }
        let Some(mut o) = self.tbdr.open.take() else {
            return (subs, dsub);
        };
        let n12 = self.n12_active();
        if self.dump.is_some() || n12 {
            if n12 {
                log_n12_spec_off();
            }
            // the textures themselves are attached: transient ones are real storage again
            for (_, a) in o.atts_mut() {
                let id = spec_id(&a.parent);
                if self.tbdr.spec.keep_resident(id) {
                    self.tbdr.spec_resident(id);
                }
            }
            self.tbdr.open = Some(o);
            return (subs, dsub);
        }
        let sig = pass_sig(
            o.colors.iter().map(|(_, a)| Some(&a.parent)),
            o.depth.as_ref().map(|a| &a.parent),
        );
        if self.tbdr.report.is_some()
            && !self.tbdr.census_shapes.contains_key(&sig)
            && self.tbdr.census_shapes.len() < tbdrspec::MAX_CENSUS
        {
            let ld = |l: &Load<()>| match l {
                Load::Load => "L",
                Load::Clear(_) => "C",
                Load::DontCare => "-",
            };
            let mut shape = format!("{}x{}:", size.0, size.1);
            for (i, a) in &o.colors {
                shape += &format!(
                    " c{i}={:?}x{}:{}",
                    a.view.format(),
                    a.view.samples(),
                    ld(&a.load)
                );
            }
            if let Some(a) = &o.depth {
                shape += &format!(
                    " ds={:?}x{}:{}{}",
                    a.view.format(),
                    a.view.samples(),
                    ld(&a.load),
                    o.stencil.as_ref().map_or("", |s| ld(&s.load))
                );
            }
            self.tbdr.census_shapes.insert(sig, shape);
        }
        let applies = self.tbdr.spec.mode.applies();
        let mut wants: Vec<(Option<usize>, Arc<Texture>)> = Vec::new();
        let mut atts = std::mem::take(&mut self.tbdr.spec_atts);
        let mut decs = std::mem::take(&mut self.tbdr.spec_decs);
        atts.clear();
        for (_, a) in o.atts_mut() {
            let p = &a.parent;
            self.tbdr.spec_track(p);
            let whole = (a.view.width(), a.view.height()) == size;
            let load = match a.load {
                Load::Load => LoadUse::Load,
                _ if whole => LoadUse::Overwrite,
                _ => LoadUse::Load,
            };
            atts.push(Attach {
                key: a.key,
                sig,
                load,
                bytes: a.bytes,
                eligible: p.levels() == 1
                    && p.slices() == 1
                    && !p.is_placed()
                    && p.storage() == vmmate_metal::StorageMode::Private
                    && (p.format().is_depth() || p.samples() > 1)
                    && !self.tbdr.lazy_depth.is_lazy(spec_id(p)),
                resident: tex_bytes(p, (p.width(), p.height()), Layers::SINGLE),
                substitutable: whole
                    && a.layers == Layers::SINGLE
                    && (a.view.width(), a.view.height()) == (p.width(), p.height())
                    && a.view.format() == p.format()
                    && a.view.samples() == p.samples(),
                pinned: p.is_placed(),
            });
        }
        self.tbdr.spec.attach_group(&atts, &mut decs);
        for ((which, a), &d) in o.atts_mut().zip(decs.iter()) {
            let p = a.parent.clone();
            if d.fallback {
                self.tbdr.spec_resident(spec_id(&p));
            }
            if d.miss.miss {
                spec_missed(&p, d.miss, "a pass loads it");
                self.tbdr.spec_released(d.miss);
            }
            if d.dont_care && applies {
                a.spec = true;
                a.dead = true;
            }
            if d.memoryless {
                let slot = match which {
                    Attachment::Color(i) => Some(i),
                    _ => None,
                };
                if !wants.iter().any(|(s, _)| s.is_none() && slot.is_none()) {
                    wants.push((slot, p));
                }
                a.memoryless = true;
            }
        }
        self.tbdr.spec_atts = atts;
        self.tbdr.spec_decs = decs;
        // depth and stencil share one texture: memoryless only when both aspects are
        let ds_ok = o.depth.as_ref().is_none_or(|a| a.memoryless)
            && o.stencil.as_ref().is_none_or(|a| a.memoryless);
        for (slot, p) in wants {
            let t = if slot.is_none() && !ds_ok {
                None
            } else {
                self.standin(&p, slot.unwrap_or(crate::pipeline::COLOR_SLOTS))
            };
            match (slot, t) {
                (Some(i), Some(t)) if i < subs.len() => subs[i] = Some(t),
                (None, Some(t)) => dsub = Some(t),
                (slot, _) => {
                    let id = spec_id(&p);
                    if self.tbdr.spec.keep_resident(id) {
                        self.tbdr.spec_resident(id);
                    }
                    for (which, a) in o.atts_mut() {
                        let same = match which {
                            Attachment::Color(i) => slot == Some(i),
                            _ => slot.is_none(),
                        };
                        if same {
                            a.memoryless = false;
                        }
                    }
                }
            }
        }
        self.tbdr.open = Some(o);
        (subs, dsub)
    }

    /// A memoryless texture like `p` for attachment slot `slot` (pooled; None when this
    /// GPU or OS makes none, after which memoryless is off).
    fn standin(&mut self, p: &Texture, slot: usize) -> Option<Arc<Texture>> {
        let key = (p.format(), p.width(), p.height(), p.samples(), slot);
        if let Some((_, t)) = self.tbdr.standins.iter().find(|(k, _)| *k == key) {
            return Some(t.clone());
        }
        let desc = vmmate_metal::TextureDesc {
            ty: if p.samples() > 1 {
                vmmate_metal::TextureType::D2Multisample
            } else {
                vmmate_metal::TextureType::D2
            },
            format: p.format(),
            width: p.width(),
            height: p.height(),
            depth: 1,
            levels: 1,
            slices: 1,
            samples: p.samples(),
            usage: vmmate_metal::TextureUsage::RENDER_TARGET,
            storage: vmmate_metal::StorageMode::Memoryless,
            cpu_optimized: false,
        };
        match self.device.new_texture(&desc) {
            Ok(t) => {
                let t = Arc::new(t);
                if self.tbdr.standins.len() >= 16 {
                    self.tbdr.standins.remove(0);
                }
                self.tbdr.standins.push((key, t.clone()));
                Some(t)
            }
            Err(e) => {
                if !STANDIN_REFUSED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    eprintln!("vmmate-gpu tbdr spec: no memoryless texture ({e}): memoryless off");
                }
                for id in self.tbdr.spec.stop_memoryless() {
                    self.tbdr.spec_resident(id);
                }
                None
            }
        }
    }

    /// After `open`: the predicted stores of the encoder just opened become DontCare.
    pub(crate) fn spec_apply(&mut self) {
        let n12 = self.n12_active();
        let Some(o) = self.tbdr.open.as_mut() else {
            return;
        };
        let Some(e) = self.cb.as_mut().and_then(|cb| cb.render_encoder()) else {
            return;
        };
        o.enc_id = Some(e.identity());
        if n12 {
            return;
        }
        for (which, a) in o.atts_mut() {
            if a.spec && !a.memoryless {
                e.set_store(which, Store::DontCare);
            }
        }
    }

    /// A Present, after [`Tbdr::frame`]: transient textures become purgeable once the GPU is
    /// past the frames that still used them.
    pub(crate) fn spec_frame(&mut self) {
        if self.n12_active() {
            self.tbdr.spec_newly.clear();
            self.tbdr.purge.clear();
            return;
        }
        if self.tbdr.spec_newly.is_empty() && self.tbdr.purge.is_empty() {
            return;
        }
        let target = self.serial + 1;
        let newly = std::mem::take(&mut self.tbdr.spec_newly);
        self.tbdr
            .purge
            .extend(newly.into_iter().map(|id| (id, target)));
        let done = self.event.signaled_value();
        let Tbdr {
            purge,
            spec,
            spec_live,
            clear_elide,
            ..
        } = &mut self.tbdr;
        purge.retain(|&(id, serial)| {
            if serial > done {
                return true;
            }
            if spec.transient(id)
                && let Some(t) = spec_live.get(&id).and_then(Weak::upgrade)
            {
                t.set_purgeable(Purgeable::Empty);
                if clear_elide.enabled() {
                    clear_elide.bump_epoch();
                }
            }
            false
        });
    }

    /// The texture behind object `id` for the policy (None: a buffer, nothing, or a texture
    /// the policy does not know and `pin` is false).
    fn spec_texture(&self, id: u32, pin: bool) -> Option<Arc<Texture>> {
        let p = self.parent_of(id)?;
        (pin || self.tbdr.spec.tracked(spec_id(p))).then(|| p.clone())
    }

    /// The tracked texture behind SRV/UAV view `id` and the aspect mask it reads.
    fn spec_view(&self, id: u32) -> Option<(Arc<Texture>, u8)> {
        let (p, aspects) = self.parent_and_aspects(id)?;
        self.tbdr
            .spec
            .tracked(spec_id(p))
            .then(|| (p.clone(), aspects))
    }

    /// Something can see `parent`'s `aspects` (command `op`); `pin`: it never speculates again.
    pub(crate) fn spec_read_texture(
        &mut self,
        parent: &Arc<Texture>,
        aspects: u8,
        pin: bool,
        op: u16,
    ) {
        let id = self.tbdr.spec_track(parent);
        let lingering = self.cb.as_ref().is_some_and(|cb| cb.in_render_pass());
        let enc = if lingering {
            self.cb.as_mut().and_then(|cb| cb.render_encoder())
        } else {
            None
        };
        let r = self.tbdr.spec_read(enc, id, aspects, pin);
        if r.fallback {
            self.tbdr.spec_resident(id);
        }
        if r.miss {
            spec_missed(parent, r, &format!("command {op:02x} reads it"));
            self.tbdr.spec_released(r);
        }
    }

    /// Under persistent pass bindings, notifies TB2 speculation of any tracked SRV or pixel
    /// UAV parent textures that remained bound across `BeginPass` (no `SetShaderResources`
    /// arrives to trigger `spec_pre`).
    pub(crate) fn spec_read_persisted_bindings(&mut self, op: u16) {
        if !self.tbdr.spec.mode.observes() || self.n12_active() {
            return;
        }
        let mut bound = Vec::new();
        for stage in 0..crate::bind::STAGES {
            for slot in crate::bind::bits128(self.bind.srv_bound[stage]) {
                if let Some(p) = &self.bind.srv_parents[stage][slot]
                    && self.tbdr.spec.tracked(spec_id(p))
                {
                    bound.push(p.clone());
                }
            }
        }
        for p in self.tbdr.ps_uavs.iter().flatten() {
            if self.tbdr.spec.tracked(spec_id(p)) {
                bound.push(p.clone());
            }
        }
        for p in bound {
            self.spec_read_texture(&p, tbdrspec::ASPECT_ALL, false, op);
        }
    }

    /// A read of texture `parent` by command `op` outside the command stream's own uses
    /// (the copy of a texture recreated with more usage).
    pub(crate) fn spec_read_parent(&mut self, parent: &Arc<Texture>, op: u16) {
        if self.tbdr.spec.mode.observes()
            && !self.n12_active()
            && self.tbdr.spec.tracked(spec_id(parent))
        {
            self.spec_read_texture(parent, tbdrspec::ASPECT_ALL, false, op);
        }
    }

    /// True iff an unopened lazy G-COVER pass overwrites (`Load::Clear` or `Load::DontCare`)
    /// `parent` (for `aspects` when given), and `parent` is tracked by TB2 speculation.
    /// Opening the pass before `spec_pre`/`spec_pre_ext` lets `spec_attach()` report the
    /// overwrite first so a pre-draw read cannot trigger a false TB2 miss (RP2 H2).
    fn unopened_pass_overwrites_parent(&self, parent: &Arc<Texture>, aspects: u8) -> bool {
        let Some(p) = self.pass.as_ref().filter(|p| !p.opened && !p.failed) else {
            return false;
        };
        if !self.tbdr.spec.tracked(spec_id(parent)) {
            return false;
        }
        for i in 0..p.count {
            if !matches!(p.loads[i], Load::Load)
                && p.parents[i]
                    .as_ref()
                    .is_some_and(|att| Arc::ptr_eq(att, parent))
            {
                return true;
            }
        }
        if p.depth_parent
            .as_ref()
            .is_some_and(|att| Arc::ptr_eq(att, parent))
        {
            let overwrites_d =
                !matches!(p.depth_load, Load::Load) && (aspects & tbdrspec::ASPECT_DEPTH) != 0;
            let overwrites_s =
                !matches!(p.stencil_load, Load::Load) && (aspects & tbdrspec::ASPECT_STENCIL) != 0;
            if overwrites_d || overwrites_s {
                return true;
            }
        }
        false
    }

    fn unopened_pass_overwrites_uses(&self, uses: &[Use]) -> bool {
        if !self.pass.as_ref().is_some_and(|p| !p.opened && !p.failed) {
            return false;
        }
        for u in uses {
            match *u {
                Use::ReadView(id) => {
                    if let Some((p, aspects)) = self.spec_view(id)
                        && self.unopened_pass_overwrites_parent(&p, aspects)
                    {
                        return true;
                    }
                }
                Use::Read(id) => {
                    if let Some(p) = self.spec_texture(id, false)
                        && self.unopened_pass_overwrites_parent(&p, tbdrspec::ASPECT_ALL)
                    {
                        return true;
                    }
                }
                Use::Pin(id) => {
                    if let Some(p) = self.spec_texture(id, true)
                        && self.unopened_pass_overwrites_parent(&p, tbdrspec::ASPECT_ALL)
                    {
                        return true;
                    }
                }
                Use::OverwriteAll(_) | Use::PinCreated(_) => {}
            }
        }
        false
    }

    /// Before command `cmd` (opcode `op`) runs: its reads (see [`tbdrspec::core_uses`]).
    pub(crate) fn spec_pre(&mut self, cmd: &vmmate_gpucmd::Cmd<'_>, op: u16) {
        if !self.tbdr.spec.mode.observes() || self.n12_active() {
            return;
        }
        let mut uses = std::mem::take(&mut self.tbdr.spec_uses);
        uses.clear();
        tbdrspec::core_uses(cmd, |u| uses.push(u));
        if self.tbdr.cover_on() && self.unopened_pass_overwrites_uses(&uses) {
            self.open_pass();
        }
        self.spec_uses(&uses, op);
        self.tbdr.spec_uses = uses;
    }

    /// [`Self::spec_pre`] for an extended command; a dispatch also reads every texture bound
    /// to the compute stage (its bindings persist across passes).
    pub(crate) fn spec_pre_ext(&mut self, cmd: &vmmate_gpucmd::Ext<'_>, op: u16) {
        use vmmate_gpucmd::Ext;
        if !self.tbdr.spec.mode.observes() || self.n12_active() {
            return;
        }
        let mut uses = std::mem::take(&mut self.tbdr.spec_uses);
        uses.clear();
        tbdrspec::ext_uses(cmd, |u| uses.push(u));
        let dispatch = matches!(cmd, Ext::Dispatch { .. } | Ext::DispatchIndirect { .. });
        if self.tbdr.cover_on()
            && (self.unopened_pass_overwrites_uses(&uses)
                || (dispatch
                    && self
                        .tbdr
                        .cs_srvs
                        .iter()
                        .chain(self.tbdr.cs_uavs.iter())
                        .flatten()
                        .any(|(p, aspects)| self.unopened_pass_overwrites_parent(p, *aspects))))
        {
            self.open_pass();
        }
        self.spec_uses(&uses, op);
        self.tbdr.spec_uses = uses;
        if dispatch {
            let mut bound = std::mem::take(&mut self.tbdr.spec_bound);
            bound.clear();
            bound.extend(
                self.tbdr
                    .cs_srvs
                    .iter()
                    .chain(self.tbdr.cs_uavs.iter())
                    .flatten()
                    .filter(|(p, _)| self.tbdr.spec.tracked(spec_id(p)))
                    .cloned(),
            );
            for (p, aspects) in &bound {
                self.spec_read_texture(p, *aspects, false, op);
            }
            bound.clear();
            self.tbdr.spec_bound = bound;
        }
    }

    fn spec_uses(&mut self, uses: &[Use], op: u16) {
        for u in uses {
            match *u {
                Use::ReadView(id) => {
                    if let Some((p, aspects)) = self.spec_view(id) {
                        self.spec_read_texture(&p, aspects, false, op);
                    }
                }
                Use::Read(id) => {
                    if let Some(p) = self.spec_texture(id, false) {
                        self.spec_read_texture(&p, tbdrspec::ASPECT_ALL, false, op);
                    }
                }
                Use::Pin(id) => {
                    if let Some(p) = self.spec_texture(id, true) {
                        self.spec_read_texture(&p, tbdrspec::ASPECT_ALL, true, op);
                    }
                }
                Use::OverwriteAll(_) | Use::PinCreated(_) => {}
            }
        }
    }

    /// After extended command `cmd` ran: what it overwrote.
    pub(crate) fn spec_post_ext(&mut self, cmd: &vmmate_gpucmd::Ext<'_>) {
        if !self.tbdr.spec.mode.observes() || self.n12_active() {
            return;
        }
        let mut uses = Vec::new();
        tbdrspec::ext_uses(cmd, |u| uses.push(u));
        for u in uses {
            match u {
                Use::OverwriteAll(id) => {
                    if let Some(p) = self.spec_texture(id, false) {
                        let id = self.tbdr.spec_track(&p);
                        self.tbdr.spec.overwrite_all(id);
                    }
                }
                // the object exists only now
                Use::PinCreated(id) => {
                    if let Some(p) = self.spec_texture(id, true) {
                        self.spec_read_texture(&p, tbdrspec::ASPECT_ALL, true, cmd.opcode());
                    }
                }
                Use::Read(_) | Use::ReadView(_) | Use::Pin(_) => {}
            }
        }
    }

    /// A ResolveSubresource folded into the pass that renders its source: it writes the
    /// whole of `dst` when the pass ends (D3D order: now), so its stores are dead.
    pub(crate) fn spec_folded_resolve(&mut self, dst: u32) {
        if !self.tbdr.spec.mode.observes() || self.n12_active() {
            return;
        }
        if let Some(p) = self.spec_texture(dst, false)
            && p.levels() == 1
            && p.slices() == 1
        {
            let id = self.tbdr.spec_track(&p);
            self.tbdr.spec.overwrite_all(id);
        }
    }

    /// A whole-view clear of `view` (of `parent`, over `layers`) of the aspects
    /// (colour, depth, stencil) arrived, after the exact reductions saw it.
    pub(crate) fn spec_cleared(
        &mut self,
        parent: &Arc<Texture>,
        view: &Arc<Texture>,
        layers: Layers,
        (color, depth, stencil): (bool, bool, bool),
    ) {
        if !self.tbdr.spec.mode.observes()
            || self.n12_active()
            || !self.tbdr.spec.tracked(spec_id(parent))
        {
            return;
        }
        self.tbdr.spec_track(parent);
        for (on, aspect) in [
            (color, tbdrspec::ASPECT_COLOR),
            (depth, tbdrspec::ASPECT_DEPTH),
            (stencil, tbdrspec::ASPECT_STENCIL),
        ] {
            if on {
                self.tbdr
                    .spec
                    .overwrite(spec_key(parent, view, layers, aspect));
            }
        }
    }

    /// An `Ext::Discard` arrived (after the exact reductions saw it).
    pub(crate) fn spec_discarded(&mut self, d: &Discarded) {
        if !self.tbdr.spec.mode.observes()
            || self.n12_active()
            || !self.tbdr.spec.tracked(spec_id(&d.parent))
        {
            return;
        }
        let id = self.tbdr.spec_track(&d.parent);
        match &d.view {
            None => self.tbdr.spec.overwrite_all(id),
            Some((v, l)) => {
                for aspect in [
                    tbdrspec::ASPECT_COLOR,
                    tbdrspec::ASPECT_DEPTH,
                    tbdrspec::ASPECT_STENCIL,
                ] {
                    self.tbdr.spec.overwrite(spec_key(&d.parent, v, *l, aspect));
                }
            }
        }
    }
}

/// A read found a store predicted dead after its encoder ended (logged once).
/// KEEP and BLIND (block TBDR-PIXEL): exact store and load reductions of an open encoder.
impl Tbdr {
    /// The open encoder's blind aspects.
    pub(crate) fn open_blind(&self) -> u8 {
        self.open.as_ref().map_or(0, |o| o.blind)
    }

    /// Turns every predicted DontCare store of the open encoder `enc` back into a real store.
    fn revive_spec(&mut self, enc: Option<&mut RenderEncoder>) {
        let Tbdr { open, spec, .. } = self;
        let (Some(o), Some(e)) = (open.as_mut(), enc) else {
            return;
        };
        if o.enc_id != Some(e.identity()) {
            return;
        }
        for (which, a) in o.atts_mut() {
            if a.spec && !a.memoryless && !a.blind {
                spec.revive(a.key);
                a.spec = false;
                a.dead = false;
                restore(e, which, a);
            }
        }
    }

    /// Before the open encoder ends in the middle of its pass (the pass reopens with Load):
    /// predicted DontCare stores become stores again, since the reopened encoder loads what
    /// this one drew (a TB2 prediction is about the pass's final contents).
    pub(crate) fn mid_pass_end(&mut self, enc: Option<&mut RenderEncoder>) {
        self.revive_spec(enc);
    }

    /// A pass encoder opened with `blind` aspects: their stores become DontCare (their memory
    /// is never written), and with `keep` every other loaded attachment stores only if a
    /// draw writes it. `blind` is 0 unless the caller loaded those aspects DontCare.
    pub(crate) fn apply_open(&mut self, e: &mut RenderEncoder, blind: u8, keep: bool) {
        let Tbdr { open, spec, .. } = self;
        let Some(o) = open.as_mut() else {
            return;
        };
        if !e.store_deferred() {
            return;
        }
        o.blind = blind;
        let (mut n, mut bytes) = (0u64, 0u64);
        for (which, a) in o.atts_mut() {
            let bit = match which {
                Attachment::Depth => dsblind::DEPTH,
                Attachment::Stencil => dsblind::STENCIL,
                Attachment::Color(_) => 0,
            };
            if blind & bit != 0 {
                // memory keeps the loaded contents: to TB2 this is not a predicted store
                // (a later read is no miss)
                if a.spec {
                    spec.exact_kill(a.key);
                }
                a.blind = true;
                a.dead = true;
                a.spec = false;
                e.set_store(which, Store::DontCare);
                n += 1;
                bytes += a.bytes;
                continue;
            }
            if keep
                && matches!(a.load, Load::Load)
                && !a.memoryless
                && a.parent.samples() <= 1
                && !a.parent.is_sparse()
            {
                a.keep = true;
                if !a.dead {
                    e.set_store_if_written(which, a.bytes);
                }
            }
        }
        if n > 0 {
            self.blind.opened_blind(n);
            if let Some(t) = self.t() {
                t.blind_aspects += n;
                t.blind_bytes += bytes;
                // (counted as loads by `opened`, which saw the pass's real load actions)
                t.loads = t.loads.saturating_sub(n);
                t.load_bytes = t.load_bytes.saturating_sub(bytes);
                t.dontcare_loads += n;
            }
        }
    }

    /// A draw touched blind aspects: the encoder was ended early.
    pub(crate) fn note_blind_split(&mut self) {
        if let Some(t) = self.t() {
            t.blind_splits += 1;
        }
    }
}

fn spec_missed(t: &Texture, r: Read, why: &str) {
    if r.first_miss {
        eprintln!(
            "vmmate-gpu tbdr spec: miss: a {:?} {}x{} x{} texture whose store was skipped is read ({why}); \
             it is stored from now on (further misses are only counted)",
            t.format(),
            t.width(),
            t.height(),
            t.samples()
        );
    }
    if r.disabled_all {
        eprintln!(
            "vmmate-gpu tbdr spec: {} textures missed: speculation off",
            tbdrspec::MAX_MISSED
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes() {
        assert_eq!(Mode::parse(None), Mode::On);
        assert_eq!(Mode::parse(Some("1")), Mode::On);
        assert_eq!(Mode::parse(Some("0")), Mode::Off);
        assert_eq!(Mode::parse(Some("verify")), Mode::Verify);
    }

    #[test]
    fn break_stats_counts_and_formats() {
        let mut s = BreakStats::default();
        s.record(BreakCause::Targets);
        s.record(BreakCause::Targets);
        s.record(BreakCause::ClearLoad);
        s.record_clear(FlushClass::of_op(
            vmmate_gpucmd::cmd::op::SET_SHADER_RESOURCES,
        ));
        s.record_reopen(BreakCause::ClearOnly);
        s.record(BreakCause::UploadBlit);
        s.record(BreakCause::CopyBlit);
        s.record(BreakCause::Compute);
        s.record(BreakCause::Commit);
        s.record(BreakCause::Resolve);
        s.record(BreakCause::Query);
        s.record(BreakCause::Present);
        s.record(BreakCause::BlindSplit);
        s.record(BreakCause::EmptyGrow);
        s.record(BreakCause::UavSplit);
        s.record_reopen(BreakCause::UavSplit);
        s.record(BreakCause::Other);
        assert_eq!(s.total_breaks(), 15);
        assert_eq!(s.total_reopens(), 2);
        let line = s.format_line(2);
        assert!(line.starts_with("vmmate-gpu tbdr breaks:"));
        assert!(line.contains("targets 1.0"));
        assert!(line.contains("clear_load 0.5"));
        assert!(line.contains("clear_only 0.5 (srv 0.5)"));
        assert!(line.contains("reopens 1.0"));
        assert!(line.contains("reopens by cause: clear_only 0.5, uav 0.5"));
        assert_eq!(
            FlushClass::of_op(vmmate_gpucmd::cmd::op::UPDATE_SUBRESOURCE),
            FlushClass::Upload
        );
        assert_eq!(
            FlushClass::of_op(vmmate_gpucmd::cmd::op::COPY_RESOURCE),
            FlushClass::Transfer
        );
        assert_eq!(
            FlushClass::of_op(vmmate_gpucmd::cmd::op::DISPATCH),
            FlushClass::Compute
        );
        assert_eq!(
            FlushClass::of_op(vmmate_gpucmd::cmd::op::BEGIN_PASS),
            FlushClass::Pass
        );
        assert_eq!(
            FlushClass::of_op(vmmate_gpucmd::cmd::op::CREATE_VIEW),
            FlushClass::Resource
        );
        assert_eq!(
            FlushClass::of_op(vmmate_gpucmd::cmd::op::PRESENT),
            FlushClass::Frame
        );
        assert_eq!(FlushClass::of_op(0xFFFF), FlushClass::Other);
    }

    #[test]
    fn trace_header_counts_real_encoders_only() {
        let trace = vec![
            TraceLine::note("ops 41".into()),
            TraceLine::note("held clears flushed by 28".into()),
            TraceLine::encoder("clear-only: Depth16Unorm".into()),
            TraceLine::encoder("1920x1080: c0=Bgra8Unormx1#0:L".into()),
        ];
        assert_eq!(count_trace_encoders(&trace), 2);
    }

    #[test]
    fn prune_clear_live_one_only_forgets_dead_entries() {
        let mut tbdr = Tbdr::new(Mode::On);
        tbdr.clear_elide.set_enabled(true);
        // No live texture at id 12345 -> prune_clear_live_one is a safe O(1) no-op.
        tbdr.prune_clear_live_one(12345);
        tbdr.clear_elide.mark_ineligible(12345);
        assert!(tbdr.clear_elide.is_pinned(12345));
        // Without a dead Weak entry in clear_live, prune_clear_live_one does not unpin it.
        tbdr.prune_clear_live_one(12345);
        assert!(tbdr.clear_elide.is_pinned(12345));
    }

    #[test]
    fn clear_enc_live_prevents_spurious_break_after_close() {
        let mut tbdr = Tbdr::new(Mode::On);
        tbdr.report = Some(Box::new(Report {
            period: Duration::from_secs(60),
            since: Instant::now(),
            t: Traffic::default(),
            trace: None,
            ids: Vec::new(),
            graph: Graph::new(),
            enc_live: false,
            last_midpass_break: None,
        }));
        tbdr.note_encoder_opened();
        tbdr.clear_enc_live();
        tbdr.note_break(BreakCause::Present, false);
        assert_eq!(tbdr.report.as_ref().unwrap().t.breaks.total_breaks(), 0);
    }

    #[test]
    fn a_forgotten_texture_is_not_capped() {
        let mut tbdr = Tbdr::new(Mode::On);
        tbdr.blind = dsblind::Policy::new(dsblind::Mode::On);
        let id = 7u64;
        // Build up blind streak, then split MAX_SPLITS times to cap `id`.
        for _ in 0..dsblind::MIN_STREAK {
            tbdr.blind.begin_pass(1, id);
            tbdr.blind.frame();
        }
        for _ in 0..dsblind::MAX_SPLITS {
            tbdr.blind.begin_pass(1, id);
            tbdr.blind.frame();
            tbdr.blind.begin_pass(1, id);
            tbdr.blind.frame();
            let b = tbdr.blind.begin_pass(1, id);
            assert_ne!(b, 0);
            let _ = tbdr.blind.touch(dsblind::DEPTH, b);
            tbdr.blind.split(id);
            tbdr.blind.frame();
        }
        // Confirm capped before forget.
        assert_eq!(tbdr.blind.begin_pass(1, id), 0, "capped before forget");
        tbdr.blind.frame();
        // Simulate dead texture weak reference pruned at frame end.
        tbdr.spec_live.insert(id, Weak::new());
        tbdr.frame();
        // After pruning dead texture, a new texture at `id` must no longer be capped.
        tbdr.blind.begin_pass(2, id);
        tbdr.blind.frame();
        tbdr.blind.begin_pass(2, id);
        tbdr.blind.frame();
        assert_ne!(
            tbdr.blind.begin_pass(2, id),
            0,
            "forgotten texture id must not remain capped in dsblind"
        );

        // Also works when TB2 speculation is off (`VMMATE_TBDR_SPEC=0`) while BLIND is on.
        let mut off = Tbdr::new(Mode::On);
        off.spec = Policy::new(tbdrspec::Mode::Off);
        off.blind = dsblind::Policy::new(dsblind::Mode::On);
        for _ in 0..dsblind::MIN_STREAK {
            off.blind.begin_pass(1, id);
            off.blind.frame();
        }
        for _ in 0..dsblind::MAX_SPLITS {
            off.blind.begin_pass(1, id);
            off.blind.frame();
            off.blind.begin_pass(1, id);
            off.blind.frame();
            let b = off.blind.begin_pass(1, id);
            let _ = off.blind.touch(dsblind::DEPTH, b);
            off.blind.split(id);
            off.blind.frame();
        }
        assert_eq!(off.blind.begin_pass(1, id), 0);
        off.blind.frame();
        off.spec_live.insert(id, Weak::new());
        off.frame();
        off.blind.begin_pass(3, id);
        off.blind.frame();
        off.blind.begin_pass(3, id);
        off.blind.frame();
        assert_ne!(off.blind.begin_pass(3, id), 0);
    }

    #[test]
    fn d32s8_census_bytes_split_depth_stencil_and_layers() {
        let layers2 = Layers { first: 0, count: 2 };
        let (d, s) = ds_aspect_bytes(
            vmmate_metal::PixelFormat::Depth32FloatStencil8,
            (1024, 1024),
            1,
            layers2,
        );
        // 1024 * 1024 * 2 layers * 4 B/px depth = 8 MiB; * 1 B/px stencil = 2 MiB.
        assert_eq!((d, s), (8 * 1024 * 1024, 2 * 1024 * 1024));
        // Single-layer 1920x1080 1x: 4 B/px depth + 1 B/px stencil.
        let (d1, s1) = ds_aspect_bytes(
            vmmate_metal::PixelFormat::Depth32FloatStencil8,
            (1920, 1080),
            1,
            Layers::SINGLE,
        );
        assert_eq!((d1, s1), (1920 * 1080 * 4, 1920 * 1080));
        // 4x MSAA scales both planes.
        let (d4, s4) = ds_aspect_bytes(
            vmmate_metal::PixelFormat::Depth32FloatStencil8,
            (64, 64),
            4,
            Layers::SINGLE,
        );
        assert_eq!((d4, s4), (64 * 64 * 4 * 4, 64 * 64 * 4));
        // Depth-only formats carry zero stencil bytes.
        assert_eq!(
            ds_aspect_bytes(
                vmmate_metal::PixelFormat::Depth32Float,
                (64, 64),
                1,
                layers2
            ),
            (64 * 64 * 2 * 4, 0)
        );
        assert_eq!(
            ds_aspect_bytes(
                vmmate_metal::PixelFormat::Depth16Unorm,
                (64, 64),
                1,
                layers2
            ),
            (64 * 64 * 2 * 2, 0)
        );
    }

    #[test]
    fn reset_spec_preserves_census_when_report_is_enabled() {
        let mut tbdr = Tbdr::new(Mode::On);
        tbdr.report = Some(Box::new(Report {
            period: Duration::from_secs(2),
            since: Instant::now(),
            t: Traffic::default(),
            trace: None,
            ids: Vec::new(),
            graph: Graph::new(),
            enc_live: false,
            last_midpass_break: None,
        }));
        tbdr.spec.set_census(true);
        tbdr.reset_spec(tbdrspec::Mode::Stores);
        tbdr.spec.attach(&Attach {
            key: Key {
                parent: 1,
                view: 10,
                aspect: tbdrspec::ASPECT_COLOR,
            },
            sig: 42,
            load: LoadUse::Overwrite,
            bytes: 128,
            eligible: false,
            resident: 128,
            substitutable: false,
            pinned: false,
        });
        assert!(
            !tbdr.spec.take_census().is_empty(),
            "reset_spec must keep census enabled when report is active"
        );
    }

    #[test]
    fn partial_ds_clear_read_mask_covers_loaded_aspects() {
        use vmmate_metal::PixelFormat::*;
        assert_eq!(
            partial_ds_clear_read_mask(Depth32FloatStencil8, true, false),
            tbdrspec::ASPECT_STENCIL
        );
        assert_eq!(
            partial_ds_clear_read_mask(Depth32FloatStencil8, false, true),
            tbdrspec::ASPECT_DEPTH
        );
        assert_eq!(
            partial_ds_clear_read_mask(Depth32FloatStencil8, true, true),
            0
        );
        assert_eq!(partial_ds_clear_read_mask(Depth32Float, true, false), 0);
        assert_eq!(
            partial_ds_clear_read_mask(Depth32Float, false, true),
            tbdrspec::ASPECT_DEPTH
        );
    }

    #[test]
    fn replace_bound_slots_updates_matching_slots_and_keeps_aspects() {
        let old = Arc::new(1u32);
        let new = Arc::new(2u32);
        let other = Arc::new(3u32);
        let mut cs_srvs = vec![
            Some((old.clone(), tbdrspec::ASPECT_DEPTH)),
            None,
            Some((other.clone(), tbdrspec::ASPECT_COLOR)),
        ];
        let mut cs_uavs = vec![Some((old.clone(), tbdrspec::ASPECT_STENCIL))];
        let mut ps_uavs = vec![Some(old.clone()), Some(other.clone())];
        replace_bound_slots(&mut cs_srvs, &mut cs_uavs, &mut ps_uavs, &old, &new);
        assert!(Arc::ptr_eq(&cs_srvs[0].as_ref().unwrap().0, &new));
        assert_eq!(cs_srvs[0].as_ref().unwrap().1, tbdrspec::ASPECT_DEPTH);
        assert!(Arc::ptr_eq(&cs_srvs[2].as_ref().unwrap().0, &other));
        assert!(Arc::ptr_eq(&cs_uavs[0].as_ref().unwrap().0, &new));
        assert_eq!(cs_uavs[0].as_ref().unwrap().1, tbdrspec::ASPECT_STENCIL);
        assert!(Arc::ptr_eq(ps_uavs[0].as_ref().unwrap(), &new));
        assert!(Arc::ptr_eq(ps_uavs[1].as_ref().unwrap(), &other));
    }

    #[test]
    fn aspect_mask_for_formats_checks_parent_first() {
        use vmmate_metal::PixelFormat::*;
        assert_eq!(
            aspect_mask_for_formats(Rgba8Unorm, Rgba8Unorm),
            tbdrspec::ASPECT_COLOR
        );
        // Colour parent can never yield a depth/stencil mask regardless of view format.
        assert_eq!(
            aspect_mask_for_formats(Rgba8Unorm, X32Stencil8),
            tbdrspec::ASPECT_COLOR
        );
        assert_eq!(
            aspect_mask_for_formats(Depth32FloatStencil8, X32Stencil8),
            tbdrspec::ASPECT_STENCIL
        );
        assert_eq!(
            aspect_mask_for_formats(Depth32FloatStencil8, Depth32FloatStencil8),
            tbdrspec::ASPECT_DEPTH
        );
        assert_eq!(
            aspect_mask_for_formats(Depth32Float, Depth32Float),
            tbdrspec::ASPECT_DEPTH
        );
        assert_eq!(
            aspect_mask_for_formats(Depth32FloatStencil8, Rgba8Unorm),
            tbdrspec::ASPECT_ALL
        );
    }
}
