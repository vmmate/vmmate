//! One D3D12 command list → `Enc12` calls (plan §5.4 pass forming, §5.5, §5.6, §13.1 H1,
//! §13.2 M2, M4, M5, L1-L4, L6).
//!
//! [`encode_list`] reads a list's Cmd12 records ([`vmmate_gpucmd::cmd12`]) from a [`Cmds`] source
//! twice: a scan for the data-independent fallback causes, then the encode pass. Set records update
//! the desired state; a draw, dispatch or copy opens the encoder it needs and applies only what
//! changed:
//!
//! - **Passes** open lazily at the first draw after a target change. A clear before the pass's
//!   first draw becomes the attachment's load action Clear, a `DiscardResource` before it the load
//!   action DontCare, otherwise Load. Clears and discards are matched by subresource (resource,
//!   level, slice), never by view id: two RTVs of one texture must see one clear. Store actions are
//!   deferred (`Unknown` at open, set before the encoder ends): DontCare after a discard of the
//!   attachment, Store otherwise. A pass ends at a target change, a clear or discard of one of its
//!   attachments, a barrier that cannot be ordered inside it (M4, every barrier in `full` mode), a
//!   dispatch, copy or resolve, an `EndPass`, and the list end. A clear no pass consumed runs as an
//!   empty clear pass at the next barrier, dispatch, copy or the list end.
//! - **API render passes** arrive in S2's form: `BeginPass` carries only the flags (suspending and
//!   resuming passes: [`suspend`]); the targets, clears and DISCARD accesses follow as `Targets`,
//!   `ClearRtv`/`ClearDsv` and `DiscardView`/`DiscardResource` records, an end resolve as a
//!   `Resolve` after `EndPass`. They form passes exactly as OMSetRenderTargets lists do.
//! - **Barriers**: see [`super::barrier`]. Each encoder open issues a full queue barrier (H1).
//!   Begin halves of split barriers are skipped, end halves are the barrier, and every barrier
//!   covers its whole resource (the subresource is ignored).
//! - **Root records and heaps**: see [`super::root`]; bound once per change through the open
//!   encoder kind's argument table.
//! - **Ids** are resolved once per list (L2) into a cache that is also the list's keepalive set:
//!   Metal 4 command buffers retain nothing, so the caller hands [`ListOut::keep`] to the reaper
//!   with the commit's serial. A missing id makes the list invalid ([`ListFail::Missing`], M2).
//! - **Unmapped VAs** (root views, vertex, index and argument buffers) read the zeroed dummy (L4).
//! - **Work notes**: [`Hooks12::note_work`] per draw or dispatch (cbbudget cost units); a budget
//!   split ([`Hooks12::split_due`]) ends the command buffer and begins another only between
//!   encoders, never inside a pass (M5).
//! - **Stats** are per list ([`Stats12`]); the caller merges them per worker and at commit (L1).
//!
//! Features that go to the replay (§5.8) are classified by the front at Close; finding one here
//! returns [`ListFail::Fallback`] with the same cause name, and the list is not committed.
//!
//! S5 (child modules): [`query`] (occlusion through the pass's visibility buffer, timestamps
//! through the job's counter heap, ResolveQueryData as a GPU copy), [`predicate`] (predicated
//! draws and dispatches as indirect calls whose arguments a kernel writes), [`suspend`] (render
//! passes suspended and resumed across the lists of one Execute12 group). Their look-ahead reads
//! [`ahead`]: one walk that copies what they need of each record, made only for a list with
//! predication or an occlusion query; the encode pass checks every record against it.

pub(crate) mod ahead;
pub(crate) mod predicate;
pub(crate) mod query;
pub(crate) mod suspend;

use suspend::{Link, PassShape};

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use vmmate_dxbc::msl::bindidx::{
    ROOT_ARGS, ROOT_HEAPS, ROOT_VERTEX_BUFFER_BASE, ROOT_VERTEX_BUFFERS,
};
use vmmate_gpucmd::cmd12::{
    self, ALL, Bind, Cmd12, Error12, IndirectArg, Limits, Reader12, Rect, TexLoc,
};
use vmmate_gpucmd::wire::List;

use super::barrier::{Bar, BarrierMode, batch_masks, batch_resources, orders_nothing, splits_pass};
use super::d3d::{clear_flags, indirect_arg, pass_flags, query_kind};
use super::enc::{
    Attachment, Backend12, BufImage, ColorAtt, DepthAtt, Enc12, IndexType, LoadAction, PassDesc,
    Prim, Scissor, Stages, StoreAction, Sub, Viewport, Visibility,
};
use super::reg::{Heap12, IndirectKind, Obj12, Reg12, Tex12, ViewTarget};
use super::root::{DataPages, RecordPages, RootFault, RootRec};
use crate::IdMap;

/// Vertex buffer slots the root model binds (input slot n at `ROOT_VERTEX_BUFFER_BASE + n`).
const VB_SLOTS: usize = ROOT_VERTEX_BUFFERS as usize;

/// Why a list goes to the replay (the `d12n_fallback{cause}` counter names).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cause {
    Predication,
    Query,
    EnhancedBarrier,
    SuspendResume,
    /// A depth-stencil source in a `Resolve` record (a render pass's depth resolve).
    DepthResolve,
    IndirectCount,
    IndirectComplex,
    IndirectMax,
    Plane,
    ClearRects,
    ClearUavKernel,
    CopyBox,
    Tessellation,
    Topology,
    UnmirroredHeap,
    VbSlot,
    LayeredView,
    /// A descriptor table in a heap that is not the bound CBV/SRV/UAV or sampler heap.
    TableHeap,
    /// A `Pso12` kind whose classic pipelines are not proven on Metal 4 encoders yet (mesh,
    /// `Native12::mesh`; compute behind `Native12::compute`).
    PsoKind,
    /// Two occlusion queries counting at once (Metal counts into one offset per pass).
    QueryOverlap,
    /// An occlusion query past index 8191 (visibility offset cap, [`query`]).
    QueryOffset,
    /// A timestamp with no counter heap entry left in the job (or no heap).
    TimestampHeap,
    /// A copy or resolve while predication is set.
    PredicatedCopy,
    /// A clear while predication is set.
    PredicatedClear,
    /// A list suspends a pass that the next list of its group does not resume.
    SuspendUnmatched,
    /// A list resumes a pass that the previous list of its group did not suspend.
    ResumeUnmatched,
    /// A resumed pass has other targets than the suspended one.
    SuspendTargets,
    /// Work between a suspended pass and its resume, or a suspending or resuming pass that is
    /// not the list's last or first.
    SuspendWork,
    /// A query in a suspended or resumed pass, or one that needs encoding between them.
    SuspendQuery,
}

impl Cause {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Cause::Predication => "predication",
            Cause::Query => "query",
            Cause::EnhancedBarrier => "enhanced_barrier",
            Cause::SuspendResume => "suspend_resume",
            Cause::DepthResolve => "depth_resolve",
            Cause::IndirectCount => "indirect_count",
            Cause::IndirectComplex => "indirect_complex",
            Cause::IndirectMax => "indirect_max",
            Cause::Plane => "plane",
            Cause::ClearRects => "clear_rects",
            Cause::ClearUavKernel => "clear_uav_kernel",
            Cause::CopyBox => "copy_box",
            Cause::Tessellation => "tessellation",
            Cause::Topology => "topology",
            Cause::UnmirroredHeap => "unmirrored_heap",
            Cause::VbSlot => "vb_slot",
            Cause::LayeredView => "layered_view",
            Cause::TableHeap => "table_heap",
            Cause::PsoKind => "pso_kind",
            Cause::QueryOverlap => "query_overlap",
            Cause::QueryOffset => "query_offset",
            Cause::TimestampHeap => "timestamp_heap",
            Cause::PredicatedCopy => "predicated_copy",
            Cause::PredicatedClear => "predicated_clear",
            Cause::SuspendUnmatched => "suspend_unmatched",
            Cause::ResumeUnmatched => "resume_unmatched",
            Cause::SuspendTargets => "suspend_targets",
            Cause::SuspendWork => "suspend_work",
            Cause::SuspendQuery => "suspend_query",
        }
    }
}

/// Why a list was not encoded. The command buffer was ended; the caller drops it uncommitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ListFail {
    /// An id the list names is missing from Reg12 or of the wrong kind (M2): the list is skipped.
    Missing(u32),
    /// A record that breaks a D3D12 rule the debug layer would report.
    Malformed(&'static str),
    /// A record the Cmd12 reader rejected (framing, opcode, value or id range): skipped like
    /// `Malformed`.
    Decode(Error12),
    /// Metal refused an encoder, or the allocator is out of data pages.
    Metal(&'static str),
    /// A feature the native path does not cover yet (§5.8).
    Fallback(Cause),
    /// A `Pso12` whose build was not ready within the wait budget (M3).
    PsoNotReady(u32),
    /// A `Pso12` whose build failed (an untranslatable shader, a refused pipeline).
    PsoFailed(u32),
}

/// The executor's callbacks during an encode.
pub(crate) trait Hooks12 {
    /// `cost` more work went into the open command buffer (`cbbudget::note_work`).
    fn note_work(&mut self, cost: u64);
    /// `cost` of work committed in buffers encoded elsewhere (a worker's list): booked on the
    /// group, not on the open command buffer.
    fn book_work(&mut self, _cost: u64) {}
    /// The work noted so far, for [`Hooks12::cut_work`].
    fn work(&self) -> u64 {
        0
    }
    /// The work noted since [`Hooks12::work`] returned `to` was dropped uncommitted (a chain
    /// cut off its job).
    fn cut_work(&mut self, _to: u64) {}
    /// Whether the open command buffer should end at the next encoder boundary (`cbbudget::over`).
    fn split_due(&mut self) -> bool {
        false
    }
}

/// No budget, no notes.
pub(crate) struct NoHooks;

impl Hooks12 for NoHooks {
    fn note_work(&mut self, _cost: u64) {}
}

/// Per-list counters, merged per worker and at commit (L1).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Stats12 {
    pub lists: u64,
    pub draws: u64,
    pub dispatches: u64,
    pub indirect: u64,
    /// Draws and dispatches skipped as no-ops or invalid (no PSO, no root signature, zero counts).
    pub skipped: u64,
    pub render_passes: u64,
    pub clear_passes: u64,
    pub resolve_passes: u64,
    /// Empty render encoders holding a timestamp taken outside a pass.
    pub stamp_passes: u64,
    pub compute_encoders: u64,
    pub queue_barriers: u64,
    pub encoder_barriers: u64,
    /// D3D12 barrier records seen.
    pub d3d_barriers: u64,
    /// S6: barriers dropped because they order nothing (a transition between two read-only
    /// states; d12n_bar_elided).
    pub bar_elided: u64,
    /// Root records written (`d12n_rootrec`).
    pub root_records: u64,
    pub heaps_binds: u64,
    pub vb_binds: u64,
    pub copies: u64,
    pub fills: u64,
    pub unmapped_va: u64,
    /// Command buffers ended early for the budget.
    pub splits: u64,
}

impl Stats12 {
    pub(crate) fn merge(&mut self, o: &Stats12) {
        let Stats12 {
            lists,
            draws,
            dispatches,
            indirect,
            skipped,
            render_passes,
            clear_passes,
            resolve_passes,
            stamp_passes,
            compute_encoders,
            queue_barriers,
            encoder_barriers,
            d3d_barriers,
            bar_elided,
            root_records,
            heaps_binds,
            vb_binds,
            copies,
            fills,
            unmapped_va,
            splits,
        } = o;
        self.lists += lists;
        self.draws += draws;
        self.dispatches += dispatches;
        self.indirect += indirect;
        self.skipped += skipped;
        self.render_passes += render_passes;
        self.clear_passes += clear_passes;
        self.resolve_passes += resolve_passes;
        self.stamp_passes += stamp_passes;
        self.compute_encoders += compute_encoders;
        self.queue_barriers += queue_barriers;
        self.encoder_barriers += encoder_barriers;
        self.d3d_barriers += d3d_barriers;
        self.bar_elided += bar_elided;
        self.root_records += root_records;
        self.heaps_binds += heaps_binds;
        self.vb_binds += vb_binds;
        self.copies += copies;
        self.fills += fills;
        self.unmapped_va += unmapped_va;
        self.splits += splits;
    }
}

/// An encoded list.
pub(crate) struct ListOut<B: Backend12> {
    /// Every object the list's commands reach, once each: the reaper releases them after the
    /// commit's serial completes.
    pub keep: Vec<Arc<Obj12<B>>>,
    pub stats: Stats12,
    /// Command buffers the list ended (1 + budget splits).
    pub buffers: u32,
}

/// A list's Cmd12 records, readable more than once (the scan, then the encode pass).
pub(crate) trait Cmds {
    /// Calls `f` on every record in order and stops at its first `Err`, which it returns. A
    /// record the reader rejects ends the walk with [`ListFail::Decode`].
    fn each(
        &mut self,
        f: &mut dyn FnMut(&Cmd12<'_>) -> Result<(), ListFail>,
    ) -> Result<(), ListFail>;
}

/// Records already decoded (tests; a producer-side list).
impl Cmds for [Cmd12<'_>] {
    fn each(
        &mut self,
        f: &mut dyn FnMut(&Cmd12<'_>) -> Result<(), ListFail>,
    ) -> Result<(), ListFail> {
        self.iter().try_for_each(f)
    }
}

/// Reads one range with `r`, in order.
fn read_range(
    mut r: Reader12<'_>,
    f: &mut dyn FnMut(&Cmd12<'_>) -> Result<(), ListFail>,
) -> Result<(), ListFail> {
    while let Some(c) = r.next() {
        f(&c.map_err(ListFail::Decode)?)?;
    }
    Ok(())
}

/// Cmd12 byte ranges in memory the executor owns, read in order.
pub(crate) struct ByteRanges<'b> {
    pub ranges: &'b [&'b [u8]],
    pub lim: Limits,
}

impl Cmds for ByteRanges<'_> {
    fn each(
        &mut self,
        f: &mut dyn FnMut(&Cmd12<'_>) -> Result<(), ListFail>,
    ) -> Result<(), ListFail> {
        for r in self.ranges {
            read_range(Reader12::new(r, self.lim), f)?;
        }
        Ok(())
    }
}

/// The byte ranges `Ext::ListClosed` names in the producer's arena (address, length), read in
/// place: each record is copied out once and only the copy is decoded, so a concurrent producer
/// write can only make a record rejected or different, never unsafe.
pub(crate) struct RawRanges {
    ranges: Vec<(u64, u32)>,
    lim: Limits,
}

impl RawRanges {
    /// # Safety
    /// Every range must lie within one mapping of the producer's arena pages that stays mapped
    /// and readable for this value's lifetime: the producer keeps the allocator's pages mapped
    /// until the consumer acknowledges the allocator's next `AllocReset`, and the consumer drops
    /// this value before it sends that acknowledgement.
    pub(crate) unsafe fn new(ranges: Vec<(u64, u32)>, lim: Limits) -> RawRanges {
        RawRanges { ranges, lim }
    }
}

impl Cmds for RawRanges {
    fn each(
        &mut self,
        f: &mut dyn FnMut(&Cmd12<'_>) -> Result<(), ListFail>,
    ) -> Result<(), ListFail> {
        for &(addr, len) in &self.ranges {
            let base = usize::try_from(addr).map_err(|_| ListFail::Malformed("range address"))?;
            // SAFETY: `RawRanges::new`'s contract: the range stays mapped and readable while
            // `self` lives, which outlasts this reader.
            let r = unsafe {
                Reader12::from_raw(
                    std::ptr::with_exposed_provenance::<u8>(base),
                    len as usize,
                    self.lim,
                )
            };
            read_range(r, f)?;
        }
        Ok(())
    }
}

/// What an inline command signature does: exactly one draw, indexed draw, dispatch or mesh
/// dispatch argument; anything else is `Complex`.
fn indirect_kind(sig: &List<'_, IndirectArg>) -> IndirectKind {
    let mut it = sig.iter();
    match (it.next(), it.next()) {
        (Some(a), None) => match a.kind {
            indirect_arg::DRAW => IndirectKind::Draw,
            indirect_arg::DRAW_INDEXED => IndirectKind::DrawIndexed,
            indirect_arg::DISPATCH => IndirectKind::Dispatch,
            indirect_arg::DISPATCH_MESH => IndirectKind::DispatchMesh,
            _ => IndirectKind::Complex,
        },
        _ => IndirectKind::Complex,
    }
}

/// The scan pass: the data-independent fallback causes of a list's records, in order (the
/// encode pass checks the same records again, so a producer write between the passes changes
/// nothing), and what the encode pass needs to know before it starts.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Scan {
    /// Predication is set (a clear or copy now goes to the replay).
    predicated: bool,
    /// The list has predication or an occlusion query: the encode pass reads [`ahead`].
    pub(crate) ahead: bool,
    /// The list has a suspending or resuming pass (it needs its [`suspend::links`] entry).
    pub(crate) chained: bool,
    /// Its timestamp queries: the entries it takes in its job's counter heap.
    pub(crate) stamps: u32,
}

impl Scan {
    /// The next record's fallback cause, if any.
    pub(crate) fn record(&mut self, c: &Cmd12<'_>) -> Option<Cause> {
        match *c {
            Cmd12::Predicate { buffer, .. } => {
                self.predicated = buffer != 0;
                self.ahead |= self.predicated;
                None
            }
            Cmd12::BeginQuery { kind, .. } if !query::occlusion(kind) => Some(Cause::Query),
            Cmd12::BeginQuery { .. } => {
                self.ahead = true;
                None
            }
            Cmd12::EndQuery {
                kind: query_kind::TIMESTAMP,
                ..
            } => {
                self.stamps = self.stamps.saturating_add(1);
                None
            }
            Cmd12::EndQuery { kind, .. } | Cmd12::ResolveQuery { kind, .. }
                if !query::occlusion(kind) && kind != query_kind::TIMESTAMP =>
            {
                Some(Cause::Query)
            }
            Cmd12::ClearRtv { .. } | Cmd12::ClearDsv { .. } | Cmd12::ClearUav { .. }
                if self.predicated =>
            {
                Some(Cause::PredicatedClear)
            }
            Cmd12::CopyBuffer { .. }
            | Cmd12::CopyResource { .. }
            | Cmd12::CopyTexture { .. }
            | Cmd12::Resolve { .. }
                if self.predicated =>
            {
                Some(Cause::PredicatedCopy)
            }
            Cmd12::Barriers12(_) => Some(Cause::EnhancedBarrier),
            Cmd12::BeginPass { flags } => {
                self.chained |= flags & (pass_flags::SUSPENDING | pass_flags::RESUMING) != 0;
                None
            }
            Cmd12::ExecuteIndirect { count, .. } if count != 0 => Some(Cause::IndirectCount),
            Cmd12::ExecuteIndirect { ref sig, .. }
                if indirect_kind(sig) == IndirectKind::Complex =>
            {
                Some(Cause::IndirectComplex)
            }
            _ => None,
        }
    }

    /// Scans every record of `cmds`: the first fallback cause ends the walk.
    pub(crate) fn of(cmds: &mut (impl Cmds + ?Sized)) -> Result<Scan, ListFail> {
        let mut s = Scan::default();
        cmds.each(&mut |c| {
            s.record(c)
                .map_or(Ok(()), |cause| Err(ListFail::Fallback(cause)))
        })?;
        Ok(s)
    }
}

/// Encodes one list (see the module docs) into `enc`, which the caller has bound to the job's
/// allocator, on its own: a suspending or resuming pass needs its group ([`encode_linked`]) and
/// goes to the replay here ([`Cause::SuspendResume`]). On `Err`, the encoder and command buffer
/// were ended (or, for a scan-time fallback or decode error, never begun) and must not be
/// committed.
pub(crate) fn encode_list<E, P, H>(
    reg: &Reg12<E::B>,
    cmds: &mut (impl Cmds + ?Sized),
    enc: &mut E,
    pages: &mut RecordPages<P>,
    hooks: &mut H,
    mode: BarrierMode,
) -> Result<ListOut<E::B>, ListFail>
where
    E: Enc12,
    P: DataPages,
    H: Hooks12,
{
    let scan = Scan::of(cmds)?;
    if scan.chained {
        return Err(ListFail::Fallback(Cause::SuspendResume));
    }
    encode_scanned(
        reg,
        cmds,
        scan,
        Link::NONE,
        &mut None,
        enc,
        pages,
        hooks,
        mode,
    )
}

/// [`encode_list`] for a list of an Execute12 group whose [`suspend::links`] entry is `link`: a
/// list that suspends ends with its pass suspended, and the caller commits it with the list that
/// resumes it in one `commit:count:` (S1 probe f; [`suspend::encode_chain`]). `shape` carries
/// the suspended pass's descriptor along the chain: the previous list's for a list that resumes,
/// this list's on return when it suspends (None otherwise and on `Err`); the caller passes one
/// slot through the group.
#[allow(
    clippy::too_many_arguments,
    reason = "encode_list's arguments plus the chain's link and shape"
)]
pub(crate) fn encode_linked<E, P, H>(
    reg: &Reg12<E::B>,
    cmds: &mut (impl Cmds + ?Sized),
    link: Link,
    shape: &mut Option<PassShape>,
    enc: &mut E,
    pages: &mut RecordPages<P>,
    hooks: &mut H,
    mode: BarrierMode,
) -> Result<ListOut<E::B>, ListFail>
where
    E: Enc12,
    P: DataPages,
    H: Hooks12,
{
    let scan = Scan::of(cmds)?;
    encode_scanned(reg, cmds, scan, link, shape, enc, pages, hooks, mode)
}

/// [`encode_linked`] without its scan pass, for a caller that has already run [`Scan::of`] on
/// `cmds` (the encode pass checks the same records again). With `link` [`Link::NONE`], a
/// suspending or resuming pass fails with [`Cause::SuspendResume`].
#[allow(
    clippy::too_many_arguments,
    reason = "encode_list's arguments plus the scan and the chain's link and shape"
)]
pub(crate) fn encode_scanned<E, P, H>(
    reg: &Reg12<E::B>,
    cmds: &mut (impl Cmds + ?Sized),
    scan: Scan,
    link: Link,
    shape: &mut Option<PassShape>,
    enc: &mut E,
    pages: &mut RecordPages<P>,
    hooks: &mut H,
    mode: BarrierMode,
) -> Result<ListOut<E::B>, ListFail>
where
    E: Enc12,
    P: DataPages,
    H: Hooks12,
{
    let recs = if scan.ahead {
        ahead::Recs::of(cmds, mode)?
    } else {
        ahead::Recs::default()
    };
    let mut l = Lst::new(reg, enc, pages, hooks, mode, link, recs);
    l.chain.shape = shape.take();
    l.enc.begin_buffer();
    l.enc.use_residency();
    let mut r = l.queries_start();
    if r.is_ok() {
        let mut at = 0;
        r = cmds.each(&mut |c| {
            l.at = at;
            at += 1;
            l.recs.check(l.at, c)?;
            l.cmd(c)
        });
        if r.is_ok() {
            r = l.recs.check_len(at);
        }
    }
    if r.is_ok() {
        r = l.finish();
    }
    match r {
        Ok(()) => {
            l.stats.lists += 1;
            *shape = l.chain.shape.take().filter(|_| link.suspends);
            Ok(ListOut {
                keep: l.keep,
                stats: l.stats,
                buffers: l.buffers,
            })
        }
        Err(e) => {
            l.abort();
            Err(e)
        }
    }
}

/// ExecuteIndirect commands unrolled per call; more go to the replay (the GPU fill route, S5).
const MAX_INDIRECT: u64 = 1 << 16;

/// D3D12's per-dimension dispatch limit (`D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION`).
const MAX_GROUPS: u32 = 65535;

fn groups_ok(g: &[u32; 3]) -> bool {
    g.iter().all(|&n| n != 0 && n <= MAX_GROUPS)
}

/// D3D12 and Metal both allow 16 viewports and scissors.
const MAX_VIEWPORTS: usize = 16;

/// The cbbudget cost of a mesh draw or dispatch of `g` groups (saturating: app-controlled).
fn groups_cost(g: &[u32; 3]) -> u64 {
    crate::cbbudget::dispatch_cost(g.iter().fold(1u64, |a, &n| a.saturating_mul(u64::from(n))))
}

/// A bound descriptor heap: its id and entry.
type HeapRef = Option<(u32, Heap12)>;

/// A subresource: (resource id, level, slice).
type SubKey = (u32, u32, u32);

/// A clear waiting for the pass that loads its subresource.
struct PendingClear<B: Backend12> {
    key: SubKey,
    view: Arc<Obj12<B>>,
    color: Option<[f32; 4]>,
    depth: Option<f32>,
    stencil: Option<u8>,
}

/// A discarded resource and the subresources a pass has loaded since (those load again).
struct PendingDiscard {
    resource: u32,
    /// (level, slice), or None for every subresource.
    sub: Option<(u32, u32)>,
    planes: u8,
    /// (level, slice, plane) a pass loaded since.
    loaded: Vec<(u32, u32, u8)>,
}

impl PendingDiscard {
    fn covers(&self, key: SubKey, plane: u8) -> bool {
        self.resource == key.0
            && self.planes & plane != 0
            && self.sub.is_none_or(|s| s == (key.1, key.2))
    }
}

/// Planes of a subresource: colour or depth, and stencil.
const PLANE_MAIN: u8 = 1;
const PLANE_STENCIL: u8 = 2;

fn plane_of(a: Attachment) -> u8 {
    if a == Attachment::Stencil {
        PLANE_STENCIL
    } else {
        PLANE_MAIN
    }
}

/// The longest partial `DiscardResource` range tracked per subresource.
const MAX_DISCARD_SUBS: u32 = 64;

/// Metal's colour attachment count (and D3D12's).
const MAX_COLORS: usize = 8;

/// Shrinks a pass to an attachment's size (the pass is the smallest of them).
fn fit<B: Backend12>(desc: &mut PassDesc<'_, B>, w: u32, h: u32) {
    if desc.width == 0 {
        (desc.width, desc.height) = (w, h);
    } else {
        (desc.width, desc.height) = (desc.width.min(w), desc.height.min(h));
    }
}

struct RenderOpen {
    rtvs: Vec<u32>,
    dsv: u32,
    /// Each attachment and its subresource.
    atts: Vec<(Attachment, SubKey)>,
    discard_at_end: Vec<Attachment>,
    width: u32,
    height: u32,
    /// The query heap its visibility buffer is (0: none).
    vis: u32,
    /// Opened with SUSPENDING (a resume follows).
    suspends: bool,
    /// Opened as part of a chain (SUSPENDING or RESUMING).
    chained: bool,
}

enum Open {
    None,
    Render(RenderOpen),
    Compute,
}

/// Render state applied to the open render encoder (Metal's defaults after an open).
struct Applied {
    pso: Option<u32>,
    viewports: Vec<Viewport>,
    scissors: Vec<Scissor>,
    blend: [f32; 4],
    sref: u32,
    bounds: (f32, f32),
}

impl Default for Applied {
    fn default() -> Self {
        Applied {
            pso: None,
            viewports: Vec::new(),
            scissors: Vec::new(),
            blend: [0.0; 4],
            sref: 0,
            bounds: (0.0, 1.0),
        }
    }
}

/// What one encoder kind's argument table holds (it persists across encoders of the kind).
#[derive(Default)]
struct Table {
    heaps: Option<u64>,
    vbs: [Option<(u64, u32)>; VB_SLOTS],
}

struct Lst<'a, E: Enc12, P: DataPages, H: Hooks12> {
    reg: &'a Reg12<E::B>,
    enc: &'a mut E,
    pages: &'a mut RecordPages<P>,
    hooks: &'a mut H,
    mode: BarrierMode,
    cache: IdMap<Arc<Obj12<E::B>>>,
    va_cache: HashMap<u64, (u64, u64)>,
    keep: Vec<Arc<Obj12<E::B>>>,
    kept: HashSet<usize>,
    stats: Stats12,
    buffers: u32,
    open: Open,
    applied: Applied,
    compute_pso_applied: Option<u32>,
    table_g: Table,
    table_c: Table,
    gfx: Option<(u32, Arc<Obj12<E::B>>)>,
    compute: Option<(u32, Arc<Obj12<E::B>>)>,
    root_g: RootRec,
    root_c: RootRec,
    heaps: (HeapRef, HeapRef),
    heaps_addr: Option<u64>,
    topology: u32,
    vbs: [Option<(u64, u32)>; VB_SLOTS],
    ib: Option<(u64, u64, IndexType)>,
    viewports: Vec<Viewport>,
    scissors: Vec<Rect>,
    blend: [f32; 4],
    sref: u32,
    bounds: (f32, f32),
    rtvs: Vec<u32>,
    dsv: u32,
    /// The bound targets passed [`Lst::targets_valid`] since the last `Targets` record.
    targets_ok: bool,
    clears: Vec<PendingClear<E::B>>,
    discards: Vec<PendingDiscard>,
    /// Scratch for one barrier record's converted entries.
    bars: Vec<Bar>,
    /// Producer and consumer stages of D3D12 barriers not emitted yet (coalesced).
    pending: Option<(Stages, Stages)>,
    /// An aliasing barrier was seen: the next barrier makes aliased memory coherent too.
    alias: bool,
    /// Resources copies or fills wrote in the open compute encoder since its last barrier.
    copy_dsts: Vec<u32>,
    /// The index of the record being encoded, and the list's look-ahead copy (empty for a
    /// list without predication or occlusion queries).
    at: usize,
    recs: ahead::Recs,
    q: query::Queries,
    pred: predicate::Pred,
    chain: suspend::Chain,
}

/// A copy end of `CopyTextureRegion` (from [`TexLoc`] by [`copy_loc`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CopyLoc {
    Sub {
        res: u32,
        sub: u32,
    },
    Footprint {
        res: u32,
        offset: u64,
        width: u32,
        height: u32,
        depth: u32,
        row_pitch: u32,
    },
}

/// `TexLoc` kind 0 is a subresource index, kind 1 a placed footprint (its format is the
/// texture's: the copy uses the texture's block layout).
fn copy_loc(l: &TexLoc) -> Result<CopyLoc, ListFail> {
    match l.kind {
        0 => Ok(CopyLoc::Sub {
            res: l.resource,
            sub: l.subresource,
        }),
        1 => Ok(CopyLoc::Footprint {
            res: l.resource,
            offset: l.offset,
            width: l.width,
            height: l.height,
            depth: l.depth,
            row_pitch: l.row_pitch,
        }),
        _ => Err(ListFail::Malformed("copy location kind")),
    }
}

/// The scissor a `D3D12_RECT` selects, clipped to a `w` × `h` target.
pub(crate) fn clip(r: Rect, w: u32, h: u32) -> Scissor {
    let (w, h) = (i64::from(w), i64::from(h));
    let x0 = i64::from(r.left).clamp(0, w);
    let y0 = i64::from(r.top).clamp(0, h);
    let x1 = i64::from(r.right).clamp(x0, w);
    let y1 = i64::from(r.bottom).clamp(y0, h);
    let (x0, y0, x1, y1) = (x0 as u32, y0 as u32, x1 as u32, y1 as u32);
    Scissor {
        x: x0,
        y: y0,
        w: x1 - x0,
        h: y1 - y0,
    }
}

/// The texture subresource behind a view.
struct ViewTex<'v, B: Backend12> {
    tex: &'v B::Texture,
    key: SubKey,
    width: u32,
    height: u32,
    samples: u32,
    is_depth: bool,
    has_stencil: bool,
}

fn view_tex<B: Backend12>(o: &Obj12<B>) -> Option<ViewTex<'_, B>> {
    let Obj12::View(v) = o else { return None };
    let ViewTarget::Texture {
        tex,
        level,
        slice,
        width,
        height,
        samples,
        is_depth,
        has_stencil,
        ..
    } = &v.target
    else {
        return None;
    };
    Some(ViewTex {
        tex,
        key: (v.resource, *level, *slice),
        width: *width,
        height: *height,
        samples: *samples,
        is_depth: *is_depth,
        has_stencil: *has_stencil,
    })
}

fn prim(topology: u32) -> Result<Option<Prim>, Cause> {
    Ok(Some(match topology {
        0 => return Ok(None),
        1 => Prim::Point,
        2 => Prim::Line,
        3 => Prim::LineStrip,
        4 => Prim::Triangle,
        5 => Prim::TriangleStrip,
        _ => return Err(Cause::Topology),
    }))
}

fn root_err(f: RootFault) -> ListFail {
    match f {
        RootFault::NoSig => ListFail::Malformed("root argument before root signature"),
        RootFault::Param(_) => ListFail::Malformed("root parameter index or kind"),
        RootFault::Range(_) => ListFail::Malformed("root constants out of range"),
    }
}

fn byte_uniform(v: u32) -> Option<u8> {
    let b = v.to_le_bytes();
    b.iter().all(|&x| x == b[0]).then_some(b[0])
}

impl<'a, E: Enc12, P: DataPages, H: Hooks12> Lst<'a, E, P, H> {
    fn new(
        reg: &'a Reg12<E::B>,
        enc: &'a mut E,
        pages: &'a mut RecordPages<P>,
        hooks: &'a mut H,
        mode: BarrierMode,
        link: Link,
        recs: ahead::Recs,
    ) -> Self {
        Lst {
            reg,
            enc,
            pages,
            hooks,
            mode,
            cache: IdMap::default(),
            va_cache: HashMap::new(),
            keep: Vec::new(),
            kept: HashSet::new(),
            stats: Stats12::default(),
            buffers: 1,
            open: Open::None,
            applied: Applied::default(),
            compute_pso_applied: None,
            table_g: Table::default(),
            table_c: Table::default(),
            gfx: None,
            compute: None,
            root_g: RootRec::default(),
            root_c: RootRec::default(),
            heaps: (None, None),
            heaps_addr: None,
            topology: 0,
            vbs: [None; VB_SLOTS],
            ib: None,
            viewports: Vec::new(),
            scissors: Vec::new(),
            blend: [0.0; 4],
            sref: 0,
            bounds: (0.0, 1.0),
            rtvs: Vec::new(),
            dsv: 0,
            targets_ok: false,
            clears: Vec::new(),
            discards: Vec::new(),
            bars: Vec::new(),
            pending: None,
            alias: false,
            copy_dsts: Vec::new(),
            at: 0,
            recs,
            q: query::Queries::default(),
            pred: predicate::Pred::default(),
            chain: suspend::Chain::new(link),
        }
    }

    fn hold(&mut self, o: &Arc<Obj12<E::B>>) {
        if self.kept.insert(Arc::as_ptr(o) as usize) {
            self.keep.push(o.clone());
        }
    }

    /// The entry for `id`, resolved once per list (L2) and kept alive with the list. A `Pso12`
    /// entry resolves to its built pipeline; both are kept, so a replaced entry voids an encode
    /// made ahead ([`Reg12::changed_since`]).
    fn obj(&mut self, id: u32) -> Result<Arc<Obj12<E::B>>, ListFail> {
        if let Some(o) = self.cache.get(&id) {
            return Ok(o.clone());
        }
        let mut o = self.reg.get(id).ok_or(ListFail::Missing(id))?;
        if let Obj12::Pso(p) = &*o {
            let built = match p.slot.get() {
                Some(Ok(built)) => built.clone(),
                Some(Err(_)) => return Err(ListFail::PsoFailed(id)),
                None => return Err(ListFail::PsoNotReady(id)),
            };
            self.hold(&o);
            o = built;
        }
        self.hold(&o);
        self.cache.insert(id, o.clone());
        Ok(o)
    }

    /// An entry of the kind `ok` accepts; another kind counts as missing.
    fn kind(
        &mut self,
        id: u32,
        ok: fn(&Obj12<E::B>) -> bool,
    ) -> Result<Arc<Obj12<E::B>>, ListFail> {
        let o = self.obj(id)?;
        if ok(&o) {
            Ok(o)
        } else {
            Err(ListFail::Missing(id))
        }
    }

    fn view(&mut self, id: u32) -> Result<Arc<Obj12<E::B>>, ListFail> {
        let v = self.kind(id, |o| view_tex(o).is_some())?;
        if let Obj12::View(vw) = &*v
            && matches!(vw.target, ViewTarget::Texture { slices, .. } if slices > 1)
        {
            return Err(ListFail::Fallback(Cause::LayeredView));
        }
        Ok(v)
    }

    /// The Metal address of a D3D12 VA and the bytes after it in its buffer; the dummy if unmapped.
    fn va(&mut self, va: u64) -> (u64, u64) {
        if let Some(&r) = self.va_cache.get(&va) {
            return r;
        }
        let r = match self.reg.resolve_va(va) {
            Some((o, addr)) => {
                let avail = match &*o {
                    Obj12::Buffer(b) => b.len.saturating_sub(addr.wrapping_sub(b.addr)),
                    _ => 0,
                };
                self.hold(&o);
                (addr, avail)
            }
            None => {
                self.stats.unmapped_va += 1;
                let len = match &**self.reg.dummy() {
                    Obj12::Buffer(b) => b.len,
                    _ => 0,
                };
                (self.reg.dummy_addr(), len)
            }
        };
        self.va_cache.insert(va, r);
        r
    }

    fn root(&mut self, bind: Bind) -> &mut RootRec {
        match bind {
            Bind::Graphics => &mut self.root_g,
            Bind::Compute => &mut self.root_c,
        }
    }

    fn cmd(&mut self, c: &Cmd12<'_>) -> Result<(), ListFail> {
        if self.predicated() {
            match c {
                Cmd12::ClearRtv { .. } | Cmd12::ClearDsv { .. } | Cmd12::ClearUav { .. } => {
                    return Err(ListFail::Fallback(Cause::PredicatedClear));
                }
                Cmd12::CopyBuffer { .. }
                | Cmd12::CopyResource { .. }
                | Cmd12::CopyTexture { .. }
                | Cmd12::Resolve { .. } => return Err(ListFail::Fallback(Cause::PredicatedCopy)),
                _ => {}
            }
        }
        match *c {
            Cmd12::SetPso { pso } => {
                let o = self.kind(pso, |o| matches!(o, Obj12::Gfx(_) | Obj12::Compute(_)))?;
                if matches!(*o, Obj12::Gfx(_)) {
                    self.gfx = Some((pso, o));
                } else {
                    self.compute = Some((pso, o));
                }
            }
            Cmd12::SetRootSig { bind, sig } => {
                let o = self.kind(sig, |o| matches!(o, Obj12::RootSig(_)))?;
                let Obj12::RootSig(rs) = &*o else {
                    return Err(ListFail::Missing(sig));
                };
                self.root(bind).set_sig(sig, rs)
            }
            Cmd12::RootConsts {
                bind,
                param,
                first,
                values,
            } => {
                let mut v = [0u32; cmd12::limits::ROOT_DWORDS as usize];
                let mut n = 0;
                for x in values.iter() {
                    let Some(slot) = v.get_mut(n) else {
                        return Err(ListFail::Malformed("more than 64 root constants"));
                    };
                    *slot = x;
                    n += 1;
                }
                self.root(bind)
                    .consts(param, first, &v[..n])
                    .map_err(root_err)?;
            }
            Cmd12::RootView { bind, param, va } => {
                let addr = if va == 0 {
                    self.reg.dummy_addr()
                } else {
                    self.va(va).0
                };
                self.root(bind).view(param, addr).map_err(root_err)?;
            }
            Cmd12::RootTable {
                bind,
                param,
                heap,
                index,
            } => {
                let bound = |h: &HeapRef| h.as_ref().is_some_and(|(id, _)| *id == heap);
                if !bound(&self.heaps.0) && !bound(&self.heaps.1) {
                    return Err(ListFail::Fallback(Cause::TableHeap));
                }
                self.root(bind).table(param, index).map_err(root_err)?;
            }
            Cmd12::SetHeaps { res, smp } => {
                let res = self.heap(res)?;
                let smp = self.heap(smp)?;
                self.heaps = (res, smp);
                self.heaps_addr = None;
            }
            Cmd12::Topology(t) => self.topology = t,
            Cmd12::VertexBuffers { first, views } => {
                for (i, v) in views.iter().enumerate() {
                    let slot = u32::try_from(i)
                        .ok()
                        .and_then(|i| first.checked_add(i))
                        .filter(|&s| s < ROOT_VERTEX_BUFFERS);
                    let Some(slot) = slot else {
                        return Err(ListFail::Fallback(Cause::VbSlot));
                    };
                    let addr = if v.va == 0 {
                        self.reg.dummy_addr()
                    } else {
                        self.va(v.va).0
                    };
                    self.vbs[slot as usize] = Some((addr, v.stride));
                }
            }
            Cmd12::IndexBuffer { va, size, format } => {
                let ty = match format {
                    0 => None,
                    cmd12::FORMAT_R16_UINT => Some(IndexType::U16),
                    cmd12::FORMAT_R32_UINT => Some(IndexType::U32),
                    _ => return Err(ListFail::Malformed("index buffer format")),
                };
                self.ib = match ty {
                    Some(ty) if va != 0 => {
                        let (addr, avail) = self.va(va);
                        Some((addr, avail.min(u64::from(size)), ty))
                    }
                    _ => None,
                };
            }
            Cmd12::Viewports(v) => {
                self.viewports.clear();
                self.viewports
                    .extend(v.iter().take(MAX_VIEWPORTS).map(|v| Viewport {
                        x: v.x,
                        y: v.y,
                        w: v.width,
                        h: v.height,
                        znear: v.min_depth,
                        zfar: v.max_depth,
                    }));
            }
            Cmd12::Scissors(s) => {
                self.scissors.clear();
                self.scissors.extend(s.iter().take(MAX_VIEWPORTS));
            }
            Cmd12::BlendFactor(b) => self.blend = b,
            Cmd12::StencilRef(r) => self.sref = r,
            Cmd12::DepthBounds { min, max } => self.bounds = (min, max),
            Cmd12::Targets { rtvs, .. } if rtvs.len() > MAX_COLORS => {
                return Err(ListFail::Malformed("more than 8 render targets"));
            }
            Cmd12::Targets { rtvs, dsv, .. } => {
                self.rtvs.clear();
                self.rtvs.extend(rtvs.iter());
                self.dsv = dsv;
                self.targets_ok = false;
            }
            Cmd12::ClearRtv { view, color, rects } => {
                let v = self.view(view)?;
                self.clear(v, Some(color), None, None, rects)?;
            }
            Cmd12::ClearDsv {
                view,
                flags,
                depth,
                stencil,
                rects,
            } => {
                let v = self.view(view)?;
                let stencil = u8::try_from(stencil)
                    .map_err(|_| ListFail::Malformed("stencil clear value"))?;
                let has_stencil = view_tex(&v).is_some_and(|t| t.has_stencil);
                let d = (flags & clear_flags::DEPTH != 0).then_some(depth);
                let s = (flags & clear_flags::STENCIL != 0 && has_stencil).then_some(stencil);
                if d.is_some() || s.is_some() {
                    self.clear(v, None, d, s, rects)?;
                }
            }
            Cmd12::ClearUav {
                view,
                uint,
                values,
                rects,
            } => {
                if !rects.is_empty() {
                    return Err(ListFail::Fallback(Cause::ClearRects));
                }
                self.clear_uav(view, &values, !uint)?
            }
            Cmd12::BeginPass { flags } => self.chain.begin_pass(flags)?,
            Cmd12::EndPass => {
                if self.chain.needs_encoder() {
                    self.ensure_render()?;
                }
                self.close();
                self.chain.end_pass();
            }
            Cmd12::Draw {
                vertices,
                instances,
                first_vertex,
                first_instance,
            } => {
                let slot = self.pred_slot()?;
                if let Some(p) = self.prepare_draw(false, vertices != 0 && instances != 0)? {
                    match slot {
                        Some(args) => self.enc.draw_indirect(p, args),
                        None => self
                            .enc
                            .draw(p, first_vertex, vertices, instances, first_instance),
                    }
                    self.drawn(crate::cbbudget::UNIT_COST);
                }
            }
            Cmd12::DrawIndexed {
                indices,
                instances,
                first_index,
                base_vertex,
                first_instance,
            } => {
                let slot = self.pred_slot()?;
                let Some((ib, ib_len, ty)) = self.ib else {
                    self.prepare_draw(false, false)?;
                    return Ok(());
                };
                let off = u64::from(first_index) * ty.size();
                let live = indices != 0 && instances != 0 && off < ib_len;
                if let Some(p) = self.prepare_draw(false, live)? {
                    match slot {
                        Some(args) => self.enc.draw_indexed_indirect(p, ty, ib, ib_len, args),
                        None => self.enc.draw_indexed(
                            p,
                            ty,
                            ib + off,
                            ib_len - off,
                            indices,
                            instances,
                            base_vertex,
                            first_instance,
                        ),
                    }
                    self.drawn(crate::cbbudget::UNIT_COST);
                }
            }
            Cmd12::DispatchMesh { x, y, z } => {
                let groups = [x, y, z];
                let slot = self.pred_slot()?;
                if self.prepare_draw(true, groups_ok(&groups))?.is_some() {
                    let (obj, mesh) = self.mesh_threads();
                    match slot {
                        Some(args) => self.enc.draw_mesh_indirect(args, obj, mesh),
                        None => self.enc.draw_mesh(groups, obj, mesh),
                    }
                    self.drawn(groups_cost(&groups));
                }
            }
            Cmd12::Dispatch { x, y, z } => {
                let groups = [x, y, z];
                let slot = self.pred_slot()?;
                if let Some(threads) = self.prepare_dispatch(groups_ok(&groups))? {
                    match slot {
                        Some(args) => self.enc.dispatch_indirect(args, threads),
                        None => self.enc.dispatch(groups, threads),
                    }
                    self.dispatched(groups_cost(&groups));
                }
            }
            Cmd12::ExecuteIndirect {
                stride,
                max,
                args,
                args_offset,
                count,
                sig,
                ..
            } => {
                if count != 0 {
                    return Err(ListFail::Fallback(Cause::IndirectCount));
                }
                self.indirect(indirect_kind(&sig), stride, max, args, args_offset)?
            }
            Cmd12::Barriers(batch) => self.barrier(batch)?,
            Cmd12::Barriers12(_) => return Err(ListFail::Fallback(Cause::EnhancedBarrier)),
            Cmd12::CopyBuffer {
                dst,
                dst_offset,
                src,
                src_offset,
                size,
            } => self.copy_buffer(dst, dst_offset, src, src_offset, size)?,
            Cmd12::CopyResource { dst, src } => self.copy_resource(dst, src)?,
            Cmd12::CopyTexture {
                dst,
                at,
                src,
                src_box,
            } => self.copy_texture(&copy_loc(&dst)?, at, &copy_loc(&src)?, src_box.as_ref())?,
            Cmd12::Resolve {
                dst,
                dst_sub,
                src,
                src_sub,
                ..
            } => self.resolve(dst, dst_sub, src, src_sub)?,
            Cmd12::DiscardResource {
                resource,
                first,
                count,
            } => self.discard_range(resource, first, count),
            Cmd12::DiscardView { view } => {
                let v = self.view(view)?;
                if let Some(t) = view_tex(&v) {
                    let planes = PLANE_MAIN | if t.has_stencil { PLANE_STENCIL } else { 0 };
                    let key = t.key;
                    self.discard(key.0, Some((key.1, key.2)), planes);
                }
            }
            Cmd12::BeginQuery { heap, kind, index } => self.begin_query(heap, kind, index)?,
            Cmd12::EndQuery { heap, kind, index } => self.end_query(heap, kind, index)?,
            Cmd12::ResolveQuery {
                heap,
                kind,
                first,
                count,
                dst,
                dst_offset,
            } => self.resolve_query(heap, kind, first, count, dst, dst_offset)?,
            Cmd12::Predicate { buffer, offset, op } => self.set_predicate(buffer, offset, op)?,
        }
        Ok(())
    }

    fn heap(&mut self, id: u32) -> Result<HeapRef, ListFail> {
        if id == 0 {
            return Ok(None);
        }
        let o = self.kind(id, |o| matches!(o, Obj12::Heap(_)))?;
        let Obj12::Heap(h) = &*o else {
            return Err(ListFail::Missing(id));
        };
        if !h.mirrored {
            return Err(ListFail::Fallback(Cause::UnmirroredHeap));
        }
        Ok(Some((id, *h)))
    }

    // ---- encoders ----

    /// Ends the open encoder (setting a pass's deferred store actions) and splits the command
    /// buffer if the budget asks for it (only here, between encoders: M5).
    fn close(&mut self) {
        match std::mem::replace(&mut self.open, Open::None) {
            Open::None => return,
            Open::Render(p) => {
                for (att, _) in p.atts.iter().filter(|_| !p.chained) {
                    let store = if p.discard_at_end.contains(att) {
                        StoreAction::DontCare
                    } else {
                        StoreAction::Store
                    };
                    self.enc.set_store(*att, store);
                }
                self.enc.end_encoder();
                if p.suspends {
                    self.chain.suspended(p.rtvs, p.dsv);
                }
            }
            Open::Compute => self.enc.end_encoder(),
        }
        self.after_encoder();
    }

    /// Ends the open encoder for a split inside an API pass. Refused inside a suspending pass:
    /// the next encoder would have to resume it with the same descriptor, so it could not take
    /// the split's barrier ordering or clear.
    fn split(&mut self) -> Result<(), ListFail> {
        if let Open::Render(p) = &self.open
            && p.suspends
        {
            return Err(ListFail::Fallback(Cause::SuspendWork));
        }
        self.close();
        Ok(())
    }

    fn after_encoder(&mut self) {
        self.pending = None;
        self.copy_dsts.clear();
        if !self.chain.open && self.hooks.split_due() {
            self.next_buffer();
        }
    }

    /// Ends the command buffer and continues the list in a new one of the same job (between
    /// encoders only: M5).
    fn next_buffer(&mut self) {
        self.enc.end_buffer();
        self.enc.begin_buffer();
        self.enc.use_residency();
        self.stats.splits += 1;
        self.buffers += 1;
        self.q.buffer_began();
    }

    /// The full queue barrier at every encoder open (H1).
    fn open_barrier(&mut self) {
        let vis = self.visibility();
        self.enc.queue_barrier(Stages::ALL, Stages::ALL, vis);
        self.stats.queue_barriers += 1;
    }

    /// Device visibility, or alias visibility once after an aliasing barrier.
    fn visibility(&mut self) -> Visibility {
        if std::mem::take(&mut self.alias) {
            Visibility::ALIAS
        } else {
            Visibility::DEVICE
        }
    }

    /// Emits the coalesced D3D12 barrier, if any, before the next command of the open encoder.
    fn emit_pending(&mut self) {
        if let Some((after, before)) = self.pending.take() {
            let vis = self.visibility();
            self.enc.encoder_barrier(after, before, vis);
            self.stats.encoder_barriers += 1;
            if after.intersects(Stages::BLIT) {
                self.copy_dsts.clear();
            }
        }
    }

    fn ensure_compute(&mut self) -> Result<(), ListFail> {
        if matches!(self.open, Open::Compute) {
            return Ok(());
        }
        self.close();
        self.chain.free()?;
        if !self.enc.open_compute() {
            return Err(ListFail::Metal("compute encoder"));
        }
        self.open = Open::Compute;
        self.compute_pso_applied = None;
        self.stats.compute_encoders += 1;
        self.open_barrier();
        Ok(())
    }

    /// Opens the pass for the current targets unless it is open.
    fn ensure_render(&mut self) -> Result<(), ListFail> {
        if let Open::Render(p) = &self.open
            && p.rtvs == self.rtvs
            && p.dsv == self.dsv
        {
            return Ok(());
        }
        if matches!(self.open, Open::Render(_)) {
            self.close();
        }
        if !self.chain.open {
            self.hoist_predicates()?;
        }
        self.close();
        if self.rtvs.len() > MAX_COLORS {
            return Err(ListFail::Malformed("more than 8 render targets"));
        }
        let colors: Vec<(u32, Arc<Obj12<E::B>>)> = {
            let mut v = Vec::new();
            for (i, &id) in self.rtvs.clone().iter().enumerate() {
                if id != 0 {
                    v.push((i as u32, self.view(id)?));
                }
            }
            v
        };
        let ds = if self.dsv != 0 {
            Some(self.view(self.dsv)?)
        } else {
            None
        };
        let (suspending, resuming) = self.chain.options(&self.rtvs, self.dsv, &self.q)?;
        let chained = suspending || resuming;
        let store = if chained {
            StoreAction::Store
        } else {
            StoreAction::Unknown
        };
        let (vis, vis_buf) = if chained {
            (0, None)
        } else {
            self.pass_heap()?
        };
        let mut atts = Vec::new();
        let mut desc = PassDesc::<E::B> {
            colors: Vec::new(),
            depth: None,
            stencil: None,
            width: 0,
            height: 0,
            samples: 1,
            visibility: match vis_buf.as_deref() {
                Some(Obj12::Buffer(b)) => Some((&b.buf, true)),
                _ => None,
            },
            suspending,
            resuming,
        };
        for (i, v) in &colors {
            let Some(t) = view_tex(v) else {
                return Err(ListFail::Missing(self.rtvs[*i as usize]));
            };
            let pc = self.take_clear(t.key);
            if resuming && pc.is_some() {
                return Err(ListFail::Fallback(Cause::SuspendWork));
            }
            let (load, clear) = match pc {
                Some(PendingClear { color: Some(c), .. }) => (LoadAction::Clear, c.map(f64::from)),
                _ => (self.load_of(t.key, PLANE_MAIN), [0.0; 4]),
            };
            fit(&mut desc, t.width, t.height);
            atts.push((Attachment::Color(*i), t.key));
            desc.colors.push(ColorAtt {
                index: *i,
                target: Sub {
                    tex: t.tex,
                    level: t.key.1,
                    slice: t.key.2,
                },
                load,
                store,
                clear,
                resolve: None,
            });
        }
        if let Some(v) = &ds {
            let Some(t) = view_tex(v) else {
                return Err(ListFail::Missing(self.dsv));
            };
            let pc = self.take_clear(t.key);
            if resuming && pc.is_some() {
                return Err(ListFail::Fallback(Cause::SuspendWork));
            }
            let sub = Sub {
                tex: t.tex,
                level: t.key.1,
                slice: t.key.2,
            };
            fit(&mut desc, t.width, t.height);
            if t.is_depth {
                let (load, clear) = match pc.as_ref().and_then(|p| p.depth) {
                    Some(d) => (LoadAction::Clear, f64::from(d)),
                    None => (self.load_of(t.key, PLANE_MAIN), 1.0),
                };
                atts.push((Attachment::Depth, t.key));
                desc.depth = Some(DepthAtt {
                    target: sub,
                    load,
                    store,
                    clear,
                });
            }
            if t.has_stencil {
                let (load, clear) = match pc.as_ref().and_then(|p| p.stencil) {
                    Some(s) => (LoadAction::Clear, u32::from(s)),
                    None => (self.load_of(t.key, PLANE_STENCIL), 0),
                };
                atts.push((Attachment::Stencil, t.key));
                desc.stencil = Some(DepthAtt {
                    target: sub,
                    load,
                    store,
                    clear,
                });
            }
        }
        if desc.width == 0 {
            let vp = self.viewports.first();
            let extent = |e: f32| (e.ceil().max(1.0) as u32).min(crate::MAX_TEXTURE_DIM);
            desc.width = vp.map_or(1, |v| extent(v.x + v.w));
            desc.height = vp.map_or(1, |v| extent(v.y + v.h));
        }
        if resuming {
            match &self.chain.shape {
                Some(s) => s.apply(&mut desc)?,
                None if self.enc.dry() => {}
                None => return Err(ListFail::Fallback(Cause::ResumeUnmatched)),
            }
        } else if suspending {
            self.chain.shape = Some(PassShape::of(&desc));
        }
        let (width, height) = (desc.width, desc.height);
        if !self.enc.open_render(&desc) {
            return Err(ListFail::Metal("render encoder"));
        }
        for (att, key) in &atts {
            self.mark_loaded(*key, plane_of(*att));
        }
        self.open = Open::Render(RenderOpen {
            rtvs: self.rtvs.clone(),
            dsv: self.dsv,
            atts,
            discard_at_end: Vec::new(),
            width,
            height,
            vis,
            suspends: suspending,
            chained,
        });
        self.applied = Applied::default();
        self.stats.render_passes += 1;
        self.open_barrier();
        self.pass_opened();
        Ok(())
    }

    // ---- clears and discards ----

    fn take_clear(&mut self, key: SubKey) -> Option<PendingClear<E::B>> {
        let i = self.clears.iter().position(|c| c.key == key)?;
        Some(self.clears.remove(i))
    }

    /// Load for a subresource plane no clear covers: DontCare after a discard of it that no pass
    /// has loaded since.
    fn load_of(&self, key: SubKey, plane: u8) -> LoadAction {
        let discarded = self
            .discards
            .iter()
            .any(|d| d.covers(key, plane) && !d.loaded.contains(&(key.1, key.2, plane)));
        if discarded {
            LoadAction::DontCare
        } else {
            LoadAction::Load
        }
    }

    fn mark_loaded(&mut self, key: SubKey, plane: u8) {
        let sub = (key.1, key.2, plane);
        for d in self.discards.iter_mut().filter(|d| d.covers(key, plane)) {
            if !d.loaded.contains(&sub) {
                d.loaded.push(sub);
            }
        }
    }

    /// Whether the open pass has `key` as an attachment.
    fn bound(&self, key: SubKey) -> bool {
        matches!(&self.open, Open::Render(p) if p.atts.iter().any(|(_, k)| *k == key))
    }

    fn clear(
        &mut self,
        view: Arc<Obj12<E::B>>,
        color: Option<[f32; 4]>,
        depth: Option<f32>,
        stencil: Option<u8>,
        rects: List<'_, Rect>,
    ) -> Result<(), ListFail> {
        let Some(t) = view_tex(&view) else {
            return Ok(());
        };
        let full = Scissor {
            x: 0,
            y: 0,
            w: t.width,
            h: t.height,
        };
        if !rects.is_empty() && !rects.iter().any(|r| clip(r, t.width, t.height) == full) {
            return Err(ListFail::Fallback(Cause::ClearRects));
        }
        let key = t.key;
        if self.bound(key) {
            self.split()?;
        }
        if let Some(p) = self.clears.iter_mut().find(|c| c.key == key) {
            p.color = color.or(p.color);
            p.depth = depth.or(p.depth);
            p.stencil = stencil.or(p.stencil);
            return Ok(());
        }
        self.clears.push(PendingClear {
            key,
            view,
            color,
            depth,
            stencil,
        });
        Ok(())
    }

    /// Runs every clear no pass consumed as its own empty pass, and forgets pending discards (a
    /// barrier, dispatch, copy or the list end may observe the resource).
    fn flush_clears(&mut self) -> Result<(), ListFail> {
        self.discards.clear();
        if self.clears.is_empty() {
            return Ok(());
        }
        self.close();
        for c in std::mem::take(&mut self.clears) {
            let Some(t) = view_tex(&c.view) else { continue };
            let sub = Sub {
                tex: t.tex,
                level: t.key.1,
                slice: t.key.2,
            };
            let mut desc = PassDesc::<E::B> {
                colors: Vec::new(),
                depth: None,
                stencil: None,
                width: t.width,
                height: t.height,
                samples: 1,
                visibility: None,
                suspending: false,
                resuming: false,
            };
            if let Some(color) = c.color {
                desc.colors.push(ColorAtt {
                    index: 0,
                    target: sub,
                    load: LoadAction::Clear,
                    store: StoreAction::Store,
                    clear: color.map(f64::from),
                    resolve: None,
                });
            }
            if let Some(d) = c.depth {
                desc.depth = Some(DepthAtt {
                    target: sub,
                    load: LoadAction::Clear,
                    store: StoreAction::Store,
                    clear: f64::from(d),
                });
            }
            if let Some(s) = c.stencil {
                desc.stencil = Some(DepthAtt {
                    target: sub,
                    load: LoadAction::Clear,
                    store: StoreAction::Store,
                    clear: u32::from(s),
                });
            }
            self.chain.free()?;
            if !self.enc.open_render(&desc) {
                return Err(ListFail::Metal("clear pass"));
            }
            self.open_barrier();
            self.enc.end_encoder();
            self.stats.clear_passes += 1;
            self.after_encoder();
        }
        Ok(())
    }

    /// `DiscardResource` (`sub` None: every subresource) or a render-pass Discard access of one
    /// subresource's `planes`. A suspending or resuming encoder stays open: its attachments
    /// store (their descriptors must match), and discarded contents may stay.
    fn discard(&mut self, res: u32, sub: Option<(u32, u32)>, planes: u8) {
        let d = PendingDiscard {
            resource: res,
            sub,
            planes,
            loaded: Vec::new(),
        };
        let mut hit = false;
        if let Open::Render(p) = &mut self.open {
            let atts: Vec<Attachment> = p
                .atts
                .iter()
                .filter(|(a, k)| d.covers(*k, plane_of(*a)))
                .map(|(a, _)| *a)
                .collect();
            hit = !atts.is_empty() && !p.chained;
            p.discard_at_end.extend(atts);
        }
        if hit {
            self.close();
        }
        for c in self.clears.iter_mut() {
            if d.covers(c.key, PLANE_MAIN) {
                (c.color, c.depth) = (None, None);
            }
            if d.covers(c.key, PLANE_STENCIL) {
                c.stencil = None;
            }
        }
        self.clears
            .retain(|c| c.color.is_some() || c.depth.is_some() || c.stencil.is_some());
        self.discards.push(d);
    }

    /// `DiscardResource` of subresources `first..first + count`. A discard only lets contents
    /// become undefined, so a partial range longer than `MAX_DISCARD_SUBS` is ignored (kept).
    fn discard_range(&mut self, res: u32, first: u32, count: u32) {
        let both = PLANE_MAIN | PLANE_STENCIL;
        let tex = match self.obj(res).ok().as_deref() {
            Some(Obj12::Texture(t)) => Some((t.mips.max(1), t.layers.max(1))),
            _ => None,
        };
        let Some((mips, layers)) = tex else {
            self.discard(res, None, both);
            return;
        };
        let per_plane = mips.saturating_mul(layers);
        let end = first.saturating_add(count);
        if count == ALL || (first == 0 && end >= per_plane.saturating_mul(2)) {
            self.discard(res, None, both);
            return;
        }
        if count > MAX_DISCARD_SUBS {
            return;
        }
        for s in first..end {
            let (plane, rem) = (s / per_plane, s % per_plane);
            let planes = match plane {
                0 => PLANE_MAIN,
                1 => PLANE_STENCIL,
                _ => continue,
            };
            self.discard(res, Some((rem % mips, rem / mips)), planes);
        }
    }

    fn clear_uav(&mut self, view: u32, values: &[u32; 4], float: bool) -> Result<(), ListFail> {
        let v = self.kind(view, |o| matches!(o, Obj12::View(_)))?;
        let Obj12::View(vw) = &*v else {
            return Err(ListFail::Missing(view));
        };
        let ViewTarget::Buffer { buf, offset, len } = &vw.target else {
            return Err(ListFail::Fallback(Cause::ClearUavKernel));
        };
        let same = values.iter().all(|&v| v == values[0]);
        let Some(byte) = byte_uniform(values[0]).filter(|_| same && (!float || values[0] == 0))
        else {
            return Err(ListFail::Fallback(Cause::ClearUavKernel));
        };
        let Obj12::Buffer(b) = &**buf else {
            return Err(ListFail::Missing(view));
        };
        if offset.checked_add(*len).is_none_or(|end| end > b.len) {
            return Err(ListFail::Malformed("UAV range past its buffer"));
        }
        if *len == 0 {
            return Ok(());
        }
        let resource = vw.resource;
        self.hold(buf);
        self.prepare_copy(resource)?;
        self.enc.fill_buffer(&b.buf, *offset, *len, byte);
        self.stats.fills += 1;
        Ok(())
    }

    // ---- barriers ----

    /// One `ResourceBarrier` call. Begin halves of split barriers are skipped; a record of only
    /// those orders nothing.
    fn barrier(&mut self, batch: List<'_, cmd12::Barrier>) -> Result<(), ListFail> {
        let mut bars = std::mem::take(&mut self.bars);
        bars.clear();
        for b in batch.iter() {
            match Bar::of(&b) {
                Ok(Some(b)) if orders_nothing(self.mode, &b) => self.stats.bar_elided += 1,
                Ok(Some(b)) => bars.push(b),
                Ok(None) => {}
                Err(what) => {
                    self.bars = bars;
                    return Err(ListFail::Malformed(what));
                }
            }
        }
        let r = if bars.is_empty() {
            Ok(())
        } else {
            self.barrier_batch(&bars)
        };
        self.bars = bars;
        r
    }

    fn barrier_batch(&mut self, batch: &[Bar]) -> Result<(), ListFail> {
        self.stats.d3d_barriers += 1;
        if batch.iter().any(|b| matches!(b, Bar::Aliasing { .. })) {
            self.alias = true;
        }
        let (after, before) = batch_masks(self.mode, batch);
        let within = match &self.open {
            Open::Render(p) => {
                let on_target =
                    batch_resources(batch).any(|r| r != 0 && p.atts.iter().any(|(_, k)| k.0 == r));
                (!on_target && !splits_pass(after, before)).then_some(Stages::RENDER)
            }
            Open::Compute => Some(Stages::COMPUTE),
            Open::None => None,
        };
        match within {
            Some(stages) => {
                let (a, b) = (after & stages, before & stages);
                if !a.is_empty() && !b.is_empty() {
                    self.add_pending(a, b);
                }
            }
            None => self.split()?,
        }
        self.flush_clears()
    }

    fn add_pending(&mut self, a: Stages, b: Stages) {
        let (pa, pb) = self.pending.unwrap_or_default();
        self.pending = Some((pa | a, pb | b));
    }

    // ---- draws ----

    /// Checks and binds for a draw; None skips it (counted). `live`: the draw does any work.
    fn prepare_draw(&mut self, mesh: bool, live: bool) -> Result<Option<Prim>, ListFail> {
        let Some((pid, pso)) = self.gfx.clone() else {
            self.stats.skipped += 1;
            return Ok(None);
        };
        let Obj12::Gfx(g) = &*pso else {
            return Err(ListFail::Missing(pid));
        };
        if g.tess {
            return Err(ListFail::Fallback(Cause::Tessellation));
        }
        let p = if mesh {
            Some(Prim::Triangle)
        } else {
            prim(self.topology).map_err(ListFail::Fallback)?
        };
        if g.mesh.is_some() != mesh || p.is_none() || !self.root_ok(false, g.root_sig)? {
            self.stats.skipped += 1;
            return Ok(None);
        }
        self.targets_valid()?;
        if !live {
            self.stats.skipped += 1;
            return Ok(None);
        }
        self.ensure_render()?;
        if self.applied.pso != Some(pid) {
            self.enc.set_render_pso(&g.pso);
            self.enc.set_depth_stencil(g.ds.as_ref());
            self.enc.set_raster(&g.raster);
            for &(index, id) in &g.samplers.slots {
                self.enc.set_sampler(index, id);
            }
            self.applied.pso = Some(pid);
        }
        self.apply_render_state();
        self.bind(false)?;
        if !mesh {
            for slot in 0..VB_SLOTS {
                if let Some((addr, stride)) = self.vbs[slot]
                    && self.table_g.vbs[slot] != Some((addr, stride))
                {
                    self.enc
                        .set_vertex_buffer(ROOT_VERTEX_BUFFER_BASE + slot as u32, addr, stride);
                    self.table_g.vbs[slot] = Some((addr, stride));
                    self.stats.vb_binds += 1;
                }
            }
        }
        self.emit_pending();
        Ok(p)
    }

    /// The bound targets are what a pass can open on (single-slice texture views), checked once
    /// per `Targets` record before a draw's liveness: draw counts are immediates the close
    /// shape leaves out, so a check with zero counts must fail as a live draw would.
    fn targets_valid(&mut self) -> Result<(), ListFail> {
        if self.targets_ok {
            return Ok(());
        }
        for i in 0..self.rtvs.len() {
            let id = self.rtvs[i];
            if id != 0 {
                self.view(id)?;
            }
        }
        if self.dsv != 0 {
            self.view(self.dsv)?;
        }
        self.targets_ok = true;
        Ok(())
    }

    fn mesh_threads(&self) -> ([u32; 3], [u32; 3]) {
        match self.gfx.as_ref().map(|(_, o)| &**o) {
            Some(Obj12::Gfx(g)) => g.mesh.unwrap_or(([1; 3], [1; 3])),
            _ => ([1; 3], [1; 3]),
        }
    }

    fn apply_render_state(&mut self) {
        let (w, h) = match &self.open {
            Open::Render(p) => (p.width, p.height),
            _ => (1, 1),
        };
        if !self.viewports.is_empty() && self.applied.viewports != self.viewports {
            self.enc.set_viewports(&self.viewports);
            self.applied.viewports.clone_from(&self.viewports);
        }
        let n = self.viewports.len().max(self.scissors.len()).max(1);
        let full = Scissor { x: 0, y: 0, w, h };
        let sc: Vec<Scissor> = (0..n)
            .map(|i| self.scissors.get(i).map_or(full, |r| clip(*r, w, h)))
            .collect();
        if self.applied.scissors != sc {
            self.enc.set_scissors(&sc);
            self.applied.scissors = sc;
        }
        if self.applied.blend != self.blend {
            self.enc.set_blend_color(self.blend);
            self.applied.blend = self.blend;
        }
        if self.applied.sref != self.sref {
            self.enc.set_stencil_ref(self.sref, self.sref);
            self.applied.sref = self.sref;
        }
        if self.applied.bounds != self.bounds {
            self.enc.set_depth_bounds(self.bounds.0, self.bounds.1);
            self.applied.bounds = self.bounds;
        }
    }

    /// Writes and binds the root record and `VmmHeaps` of a bind point if they changed.
    fn bind(&mut self, compute: bool) -> Result<(), ListFail> {
        let root = if compute {
            &mut self.root_c
        } else {
            &mut self.root_g
        };
        if let Some(addr) = root
            .flush(&mut self.pages.pages)
            .map_err(|()| ListFail::Metal("data pages"))?
        {
            self.enc.set_address(ROOT_ARGS, addr);
            self.stats.root_records += 1;
        }
        let heaps = match self.heaps_addr {
            Some(a) => a,
            None => {
                let (r, s) = (&self.heaps.0, &self.heaps.1);
                let a = self
                    .pages
                    .heaps_record(
                        r.as_ref().map(|(i, h)| (*i, h)),
                        s.as_ref().map(|(i, h)| (*i, h)),
                        self.reg.dummy_addr(),
                    )
                    .ok_or(ListFail::Metal("data pages"))?;
                self.heaps_addr = Some(a);
                a
            }
        };
        let table = if compute {
            &mut self.table_c
        } else {
            &mut self.table_g
        };
        if table.heaps != Some(heaps) {
            table.heaps = Some(heaps);
            self.enc.set_address(ROOT_HEAPS, heaps);
            self.stats.heaps_binds += 1;
        }
        Ok(())
    }

    fn drawn(&mut self, cost: u64) {
        self.stats.draws += 1;
        self.hooks.note_work(cost);
    }

    fn dispatched(&mut self, cost: u64) {
        self.stats.dispatches += 1;
        self.hooks.note_work(cost);
    }

    /// Checks and binds for a dispatch; None skips it. Returns the PSO's threads per group.
    fn prepare_dispatch(&mut self, live: bool) -> Result<Option<[u32; 3]>, ListFail> {
        let Some((pid, pso)) = self.compute.clone() else {
            self.stats.skipped += 1;
            return Ok(None);
        };
        let Obj12::Compute(c) = &*pso else {
            return Err(ListFail::Missing(pid));
        };
        if !self.root_ok(true, c.root_sig)? {
            self.stats.skipped += 1;
            return Ok(None);
        }
        self.chain.free()?;
        if !live {
            self.stats.skipped += 1;
            return Ok(None);
        }
        self.flush_clears()?;
        self.ensure_compute()?;
        if self.compute_pso_applied != Some(pid) {
            self.enc.set_compute_pso(&c.pso);
            for &(index, id) in &c.samplers.slots {
                self.enc.set_sampler(index, id);
            }
            self.compute_pso_applied = Some(pid);
        }
        self.bind(true)?;
        self.emit_pending();
        Ok(Some(c.threads))
    }

    /// Whether the bound root signature has the layout PSO's `want` was built with (a mismatch
    /// would let the shader read past the record: the draw is skipped, as the debug layer reports).
    fn root_ok(&mut self, compute: bool, want: u32) -> Result<bool, ListFail> {
        let bound = if compute {
            self.root_c.sig()
        } else {
            self.root_g.sig()
        };
        match bound {
            None => Ok(false),
            Some(s) if s == want => Ok(true),
            Some(_) => {
                let o = self.kind(want, |o| matches!(o, Obj12::RootSig(_)))?;
                let Obj12::RootSig(rs) = &*o else {
                    return Err(ListFail::Missing(want));
                };
                Ok(if compute {
                    self.root_c.matches(rs)
                } else {
                    self.root_g.matches(rs)
                })
            }
        }
    }

    /// `ExecuteIndirect` of a one-argument signature: `max` commands at `stride` from
    /// `args_offset` in buffer `args_id`, capped to those that fit in the buffer.
    fn indirect(
        &mut self,
        kind: IndirectKind,
        stride: u32,
        max: u32,
        args_id: u32,
        args_offset: u64,
    ) -> Result<(), ListFail> {
        let (args, stride, size, n) =
            self.indirect_args(kind, stride, max, args_id, args_offset)?;
        let (args, stride) = self.predicated_args(kind, args, stride, size, n, max)?;
        if n == 0 {
            match kind {
                IndirectKind::Dispatch => {
                    self.prepare_dispatch(false)?;
                }
                IndirectKind::DispatchMesh => {
                    self.prepare_draw(true, false)?;
                }
                _ => {
                    self.prepare_draw(false, false)?;
                }
            }
            return Ok(());
        }
        for i in 0..n {
            let at = args + i * stride;
            match kind {
                IndirectKind::Draw => {
                    if let Some(p) = self.prepare_draw(false, true)? {
                        self.enc.draw_indirect(p, at);
                        self.drawn(crate::cbbudget::UNIT_COST);
                    }
                }
                IndirectKind::DrawIndexed => {
                    let Some((ib, ib_len, ty)) = self.ib else {
                        self.prepare_draw(false, false)?;
                        continue;
                    };
                    if let Some(p) = self.prepare_draw(false, true)? {
                        self.enc.draw_indexed_indirect(p, ty, ib, ib_len, at);
                        self.drawn(crate::cbbudget::UNIT_COST);
                    }
                }
                IndirectKind::DispatchMesh => {
                    if self.prepare_draw(true, true)?.is_some() {
                        let (obj, mesh) = self.mesh_threads();
                        self.enc.draw_mesh_indirect(at, obj, mesh);
                        self.drawn(crate::cbbudget::UNIT_COST);
                    }
                }
                IndirectKind::Dispatch => {
                    if let Some(threads) = self.prepare_dispatch(true)? {
                        self.enc.dispatch_indirect(at, threads);
                        self.dispatched(crate::cbbudget::UNIT_COST);
                    }
                }
                IndirectKind::Complex => {}
            }
            self.stats.indirect += 1;
        }
        Ok(())
    }

    /// An ExecuteIndirect's arguments: (Metal address, stride, bytes per command, commands that
    /// fit in the argument buffer).
    fn indirect_args(
        &mut self,
        kind: IndirectKind,
        stride: u32,
        max: u32,
        args_id: u32,
        args_offset: u64,
    ) -> Result<(u64, u64, u64, u64), ListFail> {
        let size: u64 = match kind {
            IndirectKind::Draw => 16,
            IndirectKind::DrawIndexed => 20,
            IndirectKind::Dispatch | IndirectKind::DispatchMesh => 12,
            IndirectKind::Complex => return Err(ListFail::Fallback(Cause::IndirectComplex)),
        };
        let stride = u64::from(stride).max(size);
        let o = self.buffer(args_id)?;
        let Obj12::Buffer(b) = &*o else {
            return Err(ListFail::Missing(args_id));
        };
        let Some(avail) = b.len.checked_sub(args_offset) else {
            return Err(ListFail::Malformed("indirect arguments past their buffer"));
        };
        let args = b.addr + args_offset;
        let fits = if avail < size {
            0
        } else {
            (avail - size) / stride + 1
        };
        if u64::from(max) > MAX_INDIRECT {
            return Err(ListFail::Fallback(Cause::IndirectMax));
        }
        Ok((args, stride, size, u64::from(max).min(fits)))
    }

    // ---- copies ----

    /// Opens the compute encoder for a copy or fill writing `dst`, ordering it after an earlier
    /// copy to the same destination in this encoder (H1).
    fn prepare_copy(&mut self, dst: u32) -> Result<(), ListFail> {
        self.flush_clears()?;
        self.ensure_compute()?;
        self.emit_pending();
        if self.copy_dsts.contains(&dst) {
            self.enc
                .encoder_barrier(Stages::BLIT, Stages::BLIT, Visibility::DEVICE);
            self.stats.encoder_barriers += 1;
            self.copy_dsts.clear();
        }
        self.copy_dsts.push(dst);
        Ok(())
    }

    fn buffer(&mut self, id: u32) -> Result<Arc<Obj12<E::B>>, ListFail> {
        self.kind(id, |o| matches!(o, Obj12::Buffer(_)))
    }

    fn texture(&mut self, id: u32) -> Result<Arc<Obj12<E::B>>, ListFail> {
        self.kind(id, |o| matches!(o, Obj12::Texture(_)))
    }

    fn copy_buffer(
        &mut self,
        dst: u32,
        dst_off: u64,
        src: u32,
        src_off: u64,
        len: u64,
    ) -> Result<(), ListFail> {
        let (d, s) = (self.buffer(dst)?, self.buffer(src)?);
        let (Obj12::Buffer(db), Obj12::Buffer(sb)) = (&*d, &*s) else {
            return Err(ListFail::Missing(dst));
        };
        let inside = |off: u64, total: u64| off.checked_add(len).is_some_and(|e| e <= total);
        if !inside(dst_off, db.len) || !inside(src_off, sb.len) {
            return Err(ListFail::Malformed("buffer copy out of range"));
        }
        if len == 0 {
            return Ok(());
        }
        self.prepare_copy(dst)?;
        self.enc
            .copy_buffer(&sb.buf, src_off, &db.buf, dst_off, len);
        self.stats.copies += 1;
        Ok(())
    }

    fn copy_resource(&mut self, dst: u32, src: u32) -> Result<(), ListFail> {
        let (d, s) = (self.obj(dst)?, self.obj(src)?);
        match (&*d, &*s) {
            (Obj12::Buffer(db), Obj12::Buffer(sb)) => {
                self.copy_buffer(dst, 0, src, 0, db.len.min(sb.len))
            }
            (Obj12::Texture(dt), Obj12::Texture(st)) => {
                if (dt.width, dt.height, dt.depth, dt.samples)
                    != (st.width, st.height, st.depth, st.samples)
                {
                    return Err(ListFail::Malformed(
                        "CopyResource between different textures",
                    ));
                }
                let (mips, layers) = (dt.mips.min(st.mips).max(1), dt.layers.min(st.layers).max(1));
                for level in 0..mips {
                    for slice in 0..layers {
                        self.prepare_copy(dst)?;
                        let size = st.level_size(level);
                        self.enc.copy_texture(
                            Sub {
                                tex: &st.tex,
                                level,
                                slice,
                            },
                            [0; 3],
                            size,
                            Sub {
                                tex: &dt.tex,
                                level,
                                slice,
                            },
                            [0; 3],
                        );
                        self.stats.copies += 1;
                    }
                }
                Ok(())
            }
            _ => Err(ListFail::Malformed(
                "CopyResource between a buffer and a texture",
            )),
        }
    }

    fn copy_texture(
        &mut self,
        dst: &CopyLoc,
        dst_origin: [u32; 3],
        src: &CopyLoc,
        src_box: Option<&[u32; 6]>,
    ) -> Result<(), ListFail> {
        let boxed =
            |b: Option<&[u32; 6]>, whole: [u32; 3]| -> Result<([u32; 3], [u32; 3]), ListFail> {
                match b {
                    None => Ok(([0; 3], whole)),
                    Some(b) if b[3] >= b[0] && b[4] >= b[1] && b[5] >= b[2] => {
                        Ok(([b[0], b[1], b[2]], [b[3] - b[0], b[4] - b[1], b[5] - b[2]]))
                    }
                    Some(_) => Err(ListFail::Malformed("inverted copy box")),
                }
            };
        let outside = ListFail::Malformed("texture copy out of range");
        match (src, dst) {
            (CopyLoc::Sub { res: sr, sub: ss }, CopyLoc::Sub { res: dr, sub: ds }) => {
                let (so, d) = (self.texture(*sr)?, self.texture(*dr)?);
                let (Obj12::Texture(st), Obj12::Texture(dt)) = (&*so, &*d) else {
                    return Err(ListFail::Missing(*sr));
                };
                let ((sl, sslice), (dl, dslice)) = (sub_of(st, *ss)?, sub_of(dt, *ds)?);
                let (origin, size) = boxed(src_box, st.level_size(sl))?;
                let ssize = clip_region(st, sl, origin, size).ok_or(outside)?;
                let dsize = clip_region(dt, dl, dst_origin, size).ok_or(outside)?;
                let size = [0, 1, 2].map(|i| ssize[i].min(dsize[i]));
                if size.contains(&0) {
                    return Ok(());
                }
                self.prepare_copy(*dr)?;
                self.enc.copy_texture(
                    Sub {
                        tex: &st.tex,
                        level: sl,
                        slice: sslice,
                    },
                    origin,
                    size,
                    Sub {
                        tex: &dt.tex,
                        level: dl,
                        slice: dslice,
                    },
                    dst_origin,
                );
            }
            (
                CopyLoc::Footprint {
                    res: br,
                    offset,
                    width,
                    height,
                    depth,
                    row_pitch,
                    ..
                },
                CopyLoc::Sub { res: dr, sub: ds },
            ) => {
                let (b, d) = (self.buffer(*br)?, self.texture(*dr)?);
                let (Obj12::Buffer(bb), Obj12::Texture(dt)) = (&*b, &*d) else {
                    return Err(ListFail::Missing(*br));
                };
                let (dl, dslice) = sub_of(dt, *ds)?;
                if dt.has_stencil {
                    return Err(ListFail::Fallback(Cause::Plane));
                }
                let dims = [*width, *height, *depth];
                let (origin, size) = boxed(src_box, dims)?;
                if origin != [0; 3] {
                    return Err(ListFail::Fallback(Cause::CopyBox));
                }
                let layout = footprint(*offset, *row_pitch, dims, size, dt, bb.len)?;
                let size = clip_region(dt, dl, dst_origin, size).ok_or(outside)?;
                if size.contains(&0) {
                    return Ok(());
                }
                self.prepare_copy(*dr)?;
                self.enc.copy_buffer_to_texture(
                    &bb.buf,
                    layout,
                    size,
                    Sub {
                        tex: &dt.tex,
                        level: dl,
                        slice: dslice,
                    },
                    dst_origin,
                );
            }
            (
                CopyLoc::Sub { res: sr, sub: ss },
                CopyLoc::Footprint {
                    res: br,
                    offset,
                    width,
                    height,
                    depth,
                    row_pitch,
                    ..
                },
            ) => {
                let (so, b) = (self.texture(*sr)?, self.buffer(*br)?);
                let (Obj12::Texture(st), Obj12::Buffer(bb)) = (&*so, &*b) else {
                    return Err(ListFail::Missing(*sr));
                };
                let (sl, sslice) = sub_of(st, *ss)?;
                if st.has_stencil {
                    return Err(ListFail::Fallback(Cause::Plane));
                }
                if dst_origin != [0; 3] {
                    return Err(ListFail::Fallback(Cause::CopyBox));
                }
                let dims = [*width, *height, *depth];
                let (origin, size) = boxed(src_box, dims)?;
                let layout = footprint(*offset, *row_pitch, dims, size, st, bb.len)?;
                let size = clip_region(st, sl, origin, size).ok_or(outside)?;
                if size.contains(&0) {
                    return Ok(());
                }
                self.prepare_copy(*br)?;
                self.enc.copy_texture_to_buffer(
                    Sub {
                        tex: &st.tex,
                        level: sl,
                        slice: sslice,
                    },
                    origin,
                    size,
                    &bb.buf,
                    layout,
                );
            }
            (CopyLoc::Footprint { .. }, CopyLoc::Footprint { .. }) => {
                return Err(ListFail::Malformed("footprint to footprint copy"));
            }
        }
        self.stats.copies += 1;
        Ok(())
    }

    /// `ResolveSubresource`: an empty pass that loads the source and stores it and its resolve
    /// (D3D12 keeps the multisampled source).
    fn resolve(&mut self, dst: u32, dst_sub: u32, src: u32, src_sub: u32) -> Result<(), ListFail> {
        let (so, d) = (self.texture(src)?, self.texture(dst)?);
        let (Obj12::Texture(st), Obj12::Texture(dt)) = (&*so, &*d) else {
            return Err(ListFail::Missing(src));
        };
        if st.is_depth {
            return Err(ListFail::Fallback(Cause::DepthResolve));
        }
        if st.samples <= 1 || dt.samples > 1 {
            return Err(ListFail::Malformed(
                "resolve needs a multisampled source and a single-sampled destination",
            ));
        }
        let (sl, sslice) = sub_of(st, src_sub)?;
        let (dl, dslice) = sub_of(dt, dst_sub)?;
        let [width, height, _] = st.level_size(sl);
        if dt.level_size(dl)[..2] != [width, height] {
            return Err(ListFail::Malformed("resolve between different sizes"));
        }
        self.flush_clears()?;
        self.close();
        let desc = PassDesc::<E::B> {
            colors: vec![ColorAtt {
                index: 0,
                target: Sub {
                    tex: &st.tex,
                    level: sl,
                    slice: sslice,
                },
                load: LoadAction::Load,
                store: StoreAction::StoreAndResolve,
                clear: [0.0; 4],
                resolve: Some(Sub {
                    tex: &dt.tex,
                    level: dl,
                    slice: dslice,
                }),
            }],
            depth: None,
            stencil: None,
            width,
            height,
            samples: st.samples,
            visibility: None,
            suspending: false,
            resuming: false,
        };
        self.chain.free()?;
        if !self.enc.open_render(&desc) {
            return Err(ListFail::Metal("resolve pass"));
        }
        self.open_barrier();
        self.enc.end_encoder();
        self.stats.resolve_passes += 1;
        self.after_encoder();
        Ok(())
    }

    fn finish(&mut self) -> Result<(), ListFail> {
        self.close();
        self.flush_clears()?;
        self.queries_finish()?;
        self.chain.finish()?;
        self.enc.end_buffer();
        Ok(())
    }

    /// Ends whatever is open after a failure (a pass stores nothing); the caller drops the buffer
    /// uncommitted.
    fn abort(&mut self) {
        match std::mem::replace(&mut self.open, Open::None) {
            Open::None => {}
            Open::Render(p) => {
                for (att, _) in &p.atts {
                    self.enc.set_store(*att, StoreAction::DontCare);
                }
                self.enc.end_encoder();
            }
            Open::Compute => self.enc.end_encoder(),
        }
        self.enc.end_buffer();
    }
}

/// (level, slice) of a D3D12 subresource index: the stencil plane goes to the replay, anything
/// else past the texture is malformed.
fn sub_of<B: Backend12>(t: &Tex12<B>, sub: u32) -> Result<(u32, u32), ListFail> {
    if let Some(ls) = t.sub(sub) {
        return Ok(ls);
    }
    let per_plane = t.mips.max(1).saturating_mul(t.layers.max(1));
    if t.has_stencil && sub / per_plane == 1 {
        Err(ListFail::Fallback(Cause::Plane))
    } else {
        Err(ListFail::Malformed("subresource"))
    }
}

/// The part of a `size` region at `origin` that lies in mip `level`: a block-compressed region
/// may run to the next whole block (D3D12 copies whole blocks of a small mip) and Metal gets the
/// size clipped to the mip. None when the region leaves the mip's blocks.
fn clip_region<B: Backend12>(
    t: &Tex12<B>,
    level: u32,
    origin: [u32; 3],
    size: [u32; 3],
) -> Option<[u32; 3]> {
    let l = t.level_size(level);
    let block = [t.block_w.max(1), t.block_h.max(1), 1];
    let mut out = [0; 3];
    for i in 0..3 {
        let end = origin[i].checked_add(size[i])?;
        let whole = l[i].div_ceil(block[i]).checked_mul(block[i])?;
        if end > whole {
            return None;
        }
        out[i] = end.min(l[i]).saturating_sub(origin[i]);
    }
    Some(out)
}

/// The buffer side of a footprint copy of `size` texels. Refuses a copy larger than the footprint,
/// a row pitch shorter than the footprint's row, and a footprint that runs past the buffer: the
/// GPU then never touches memory outside it.
fn footprint<B: Backend12>(
    offset: u64,
    row_pitch: u32,
    dims: [u32; 3],
    size: [u32; 3],
    t: &Tex12<B>,
    buf_len: u64,
) -> Result<BufImage, ListFail> {
    let bad = Err(ListFail::Malformed("footprint past its buffer"));
    if (0..3).any(|i| size[i] > dims[i]) {
        return bad;
    }
    let row = u64::from(dims[0].div_ceil(t.block_w.max(1))) * u64::from(t.block_bytes.max(1));
    if u64::from(row_pitch) < row {
        return bad;
    }
    let rows = u64::from(dims[1].div_ceil(t.block_h.max(1)));
    let image = u64::from(row_pitch) * rows;
    let need = match (rows * u64::from(dims[2].max(1))).checked_sub(1) {
        None => Some(offset),
        Some(n) => u64::from(row_pitch)
            .checked_mul(n)
            .and_then(|b| b.checked_add(row))
            .and_then(|b| b.checked_add(offset)),
    };
    if need.is_none_or(|n| n > buf_len) || image > u64::from(u32::MAX) {
        return bad;
    }
    Ok(BufImage {
        offset,
        row_pitch,
        image_pitch: image as u32,
    })
}
