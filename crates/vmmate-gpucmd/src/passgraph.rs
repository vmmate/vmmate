//! Pass graph (block PG1, docs/designs/gpu-2x-plan.md): which render passes of a frame could
//! share one render encoder if passes were allowed to move past independent work, the way
//! DXMT's encoder list does (`ArgumentEncodingContext::flushCommands` and
//! `checkEncoderRelation` in DXMT's dxmt_context.cpp, studied for its design only).
//!
//! The executor merges a pass into the encoder of the pass right before it (`passes.rs`). A
//! frame often renders A, then an independent B, then A again: the second A loads every
//! attachment the first one stored. Moving the first A's draws down to the second A's
//! encoder removes one encoder, the first A's stores and the second A's loads, as long as
//! nothing in between reads or writes A's attachments and A reads nothing written in between.
//!
//! This module is the planner, pure and host-tested: the executor feeds it one frame of
//! passes (attachments with load actions, the textures their draws can read) and barriers
//! (encoders it does not move, command buffer commits), and [`plan`] says what a reordering
//! encoder could merge. Today the executor only counts (`VMMATE_GPU_STATS`, the `tbdr
//! reorder` line); applying a plan is block PG2.
//!
//! Rules, for a pass `j` sinking towards a later pass `i` (checked against every pass `k` it
//! passes on the way):
//! - `j` and `k` conflict when one's attachments are the other's attachments or reads (a
//!   texture is its parent: views of one texture alias). Opaque passes (UAV or stream output
//!   writes, reads the executor cannot name) conflict with everything.
//! - a barrier stops `j`; a commit stops it only in the in-buffer model.
//! - `j` merges into `i` when both attach the same views in the same slots, `i` loads each of
//!   them (Load or DontCare: a Clear would erase `j`'s work) and `i` reads none of them.
//!   The merged encoder takes `j`'s load actions and runs `j`'s draws first.
//! - passes are scanned from the end of the frame backwards and each pass merges into the
//!   first later match it reaches, at most [`WINDOW`] passes ahead (DXMT's order and bound).

use crate::cmd::{Cmd, Ext};
use alloc::vec::Vec;

/// Passes a pass looks ahead for a merge (DXMT: `kEncoderOptimizerThreshold`).
pub const WINDOW: usize = 64;
/// Nodes one frame records; past it the frame is not planned (counted as overflowed).
pub const MAX_NODES: usize = 8192;
/// Reads recorded per pass; past it the pass is opaque.
pub const MAX_READS: usize = 256;
/// Shader resource slots per stage (D3D11's 128); a bind at or past it is ignored.
pub const MAX_SRV_SLOTS: u32 = 128;
/// Nodes one scan visits per window pass (merged-away passes and, relaxed, skipped barriers
/// count too), so a scan stays O(window).
pub const SCAN_PER_WINDOW: usize = 4;

/// An attachment's load action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadKind {
    Load,
    Clear,
    DontCare,
}

/// Attachment slots: colours 0-7, then depth and stencil.
pub const DEPTH_SLOT: u8 = 8;
pub const STENCIL_SLOT: u8 = 9;

/// One attachment of a pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Att {
    /// The texture the view was cut from (an opaque identity chosen by the caller).
    pub parent: u64,
    /// The view itself: a merge needs the same view, not just the same texture.
    pub view: u64,
    pub slot: u8,
    pub load: LoadKind,
    /// Bytes one load or one store of it moves.
    pub bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Barrier {
    /// An encoder that is not moved (blit, compute, resolve).
    Encoder,
    /// A command buffer commit.
    Commit,
    /// A buffer update (UpdateSubresource of a buffer, a mapped region replaced): a pass that
    /// read the buffer before it must stay before it unless the update renames the buffer.
    Update,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    Pass(Pass),
    Barrier(Barrier),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pass {
    /// Sorted by slot, one per slot.
    pub atts: Vec<Att>,
    /// Parents the pass's draws can read, sorted and deduplicated.
    pub reads: Vec<u64>,
    pub opaque: bool,
}

/// What a plan saves, summed over frames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub frames: u64,
    /// Render encoders before the plan.
    pub encoders: u64,
    /// Passes merged into a later pass (each removes one encoder).
    pub merges: u64,
    /// Merges that move draws past a commit or a buffer update (relaxed model only).
    pub relaxed_only: u64,
    /// Loads and stores the merges remove, and their bytes.
    pub loads: u64,
    pub load_bytes: u64,
    pub stores: u64,
    pub store_bytes: u64,
    /// Why scans stopped without a merge.
    pub stop_conflict: u64,
    pub stop_barrier: u64,
    pub stop_window: u64,
    /// Frames too long to plan.
    pub overflowed: u64,
}

impl Outcome {
    pub fn add(&mut self, o: &Outcome) {
        self.frames += o.frames;
        self.encoders += o.encoders;
        self.merges += o.merges;
        self.relaxed_only += o.relaxed_only;
        self.loads += o.loads;
        self.load_bytes += o.load_bytes;
        self.stores += o.stores;
        self.store_bytes += o.store_bytes;
        self.stop_conflict += o.stop_conflict;
        self.stop_barrier += o.stop_barrier;
        self.stop_window += o.stop_window;
        self.overflowed += o.overflowed;
    }
}

/// One merge of a plan: the pass at `from` runs at the start of the pass at `into`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Merge {
    pub from: usize,
    pub into: usize,
}

/// Whether two sorted lists share an element.
fn overlaps(a: &[u64], b: &[u64]) -> bool {
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            core::cmp::Ordering::Less => i += 1,
            core::cmp::Ordering::Greater => j += 1,
            core::cmp::Ordering::Equal => return true,
        }
    }
    false
}

fn att_parents(p: &Pass) -> Vec<u64> {
    let mut v: Vec<u64> = p.atts.iter().map(|a| a.parent).collect();
    v.sort_unstable();
    v.dedup();
    v
}

fn union(a: &[u64], b: &[u64]) -> Vec<u64> {
    let mut v = Vec::with_capacity(a.len() + b.len());
    v.extend_from_slice(a);
    v.extend_from_slice(b);
    v.sort_unstable();
    v.dedup();
    v
}

/// Whether `a` and `b` may not swap (running them in the other order could change a result).
pub fn conflict(a: &Pass, b: &Pass) -> bool {
    conflict_with(a, &att_parents(a), b, &att_parents(b))
}

/// [`conflict`] with each pass's attachment parents (`att_parents`) given.
fn conflict_with(a: &Pass, pa: &[u64], b: &Pass, pb: &[u64]) -> bool {
    a.opaque || b.opaque || overlaps(pa, pb) || overlaps(pa, &b.reads) || overlaps(pb, &a.reads)
}

/// Whether `j`'s draws may run at the start of `i`'s encoder.
pub fn mergeable(j: &Pass, i: &Pass) -> bool {
    mergeable_with(j, &att_parents(j), i)
}

/// [`mergeable`] with `j`'s attachment parents given.
fn mergeable_with(j: &Pass, pj: &[u64], i: &Pass) -> bool {
    if j.opaque || i.opaque || j.atts.is_empty() || j.atts.len() != i.atts.len() {
        return false;
    }
    let same = j
        .atts
        .iter()
        .zip(&i.atts)
        .all(|(a, b)| a.slot == b.slot && a.view == b.view && a.parent == b.parent);
    same && i.atts.iter().all(|a| a.load != LoadKind::Clear) && !overlaps(pj, &i.reads)
}

/// Plans one frame. `relaxed`: commits and buffer updates do not stop a pass (as if command
/// buffers were cut after planning and every buffer update renamed its buffer: an upper
/// bound). Returns the merges in the order made.
pub fn plan(nodes: &[Node], window: usize, relaxed: bool) -> (Vec<Merge>, Outcome) {
    let mut out = Outcome {
        frames: 1,
        ..Outcome::default()
    };
    let mut merges = Vec::new();
    if nodes.len() > MAX_NODES {
        out.overflowed = 1;
        return (merges, out);
    }
    let mut work: Vec<Option<Pass>> = nodes
        .iter()
        .map(|n| match n {
            Node::Pass(p) => Some(p.clone()),
            Node::Barrier(_) => None,
        })
        .collect();
    out.encoders = work.iter().filter(|p| p.is_some()).count() as u64;
    let parents: Vec<Vec<u64>> = work
        .iter()
        .map(|p| p.as_ref().map(att_parents).unwrap_or_default())
        .collect();
    for j in (0..nodes.len()).rev() {
        let Some(pj) = work[j].take() else {
            continue;
        };
        if pj.opaque {
            work[j] = Some(pj);
            continue;
        }
        let mut skipped = 0u64;
        let mut seen = 0usize;
        let mut into = None;
        for i in j + 1..nodes.len() {
            if i - j > window.saturating_mul(SCAN_PER_WINDOW) {
                out.stop_window += 1;
                break;
            }
            if let Node::Barrier(b) = nodes[i] {
                if b != Barrier::Encoder && relaxed {
                    skipped += 1;
                    continue;
                }
                out.stop_barrier += 1;
                break;
            }
            let Some(pi) = work[i].as_ref() else {
                continue;
            };
            seen += 1;
            if seen > window {
                out.stop_window += 1;
                break;
            }
            if mergeable_with(&pj, &parents[j], pi) {
                into = Some(i);
                break;
            }
            if conflict_with(&pj, &parents[j], pi, &parents[i]) {
                out.stop_conflict += 1;
                break;
            }
        }
        let Some(i) = into else {
            work[j] = Some(pj);
            continue;
        };
        let merged = work[i].as_mut().expect("a pass");
        for (a, b) in pj.atts.iter().zip(merged.atts.iter_mut()) {
            out.stores += 1;
            out.store_bytes += a.bytes;
            if b.load == LoadKind::Load {
                out.loads += 1;
                out.load_bytes += b.bytes;
            }
            b.load = a.load;
        }
        merged.reads = union(&pj.reads, &merged.reads);
        out.merges += 1;
        out.relaxed_only += u64::from(skipped > 0);
        merges.push(Merge { from: j, into: i });
    }
    (merges, out)
}

/// What core command `cmd` is to the graph: None, or the barrier a pass may not move past. A
/// barrier is anything that writes or reads
/// GPU memory outside a render pass, or orders work against the CPU (a fence). Creates,
/// destroys (an encoder keeps what it uses), state, draws, clears (they reach the graph as
/// passes) and Presents (the frame's end) are not. UpdateSubresource is an [`Barrier::Update`];
/// the caller makes it an encoder barrier when its target is a texture.
pub fn core_barrier(cmd: &Cmd<'_>) -> Option<Barrier> {
    if let Cmd::UpdateSubresource { .. } = cmd {
        return Some(Barrier::Update);
    }
    let free = matches!(
        cmd,
        Cmd::CreateBuffer { .. }
            | Cmd::CreateTexture2D { .. }
            | Cmd::CreateView { .. }
            | Cmd::CreateShader { .. }
            | Cmd::CreateInputLayout { .. }
            | Cmd::CreateBlendState { .. }
            | Cmd::CreateRasterizerState { .. }
            | Cmd::CreateDepthStencilState { .. }
            | Cmd::CreateSampler { .. }
            | Cmd::Destroy { .. }
            | Cmd::BeginPass { .. }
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
            | Cmd::ClearRenderTargetView { .. }
            | Cmd::ClearDepthStencilView { .. }
            | Cmd::Draw { .. }
            | Cmd::DrawIndexed { .. }
            | Cmd::Present { .. }
    );
    (!free).then_some(Barrier::Encoder)
}

/// [`core_barrier`] for an extended command: creates, bindings, hints and draws (indirect ones
/// too) are not barriers, and a mapped buffer's new region (`BufferMemory`) is an update.
/// Placements and tile mappings (aliasing), discards, queries and lane syncs are.
pub fn ext_barrier(cmd: &Ext<'_>) -> Option<Barrier> {
    if let Ext::BufferMemory { .. } = cmd {
        return Some(Barrier::Update);
    }
    let free = matches!(
        cmd,
        Ext::CreateTexture1D { .. }
            | Ext::CreateTexture3D { .. }
            | Ext::PresentRegion { .. }
            | Ext::CreateUnorderedAccessView { .. }
            | Ext::SetComputeShader { .. }
            | Ext::SetUnorderedAccessViews { .. }
            | Ext::SetGeometryShader { .. }
            | Ext::CreateStreamOutput { .. }
            | Ext::PrewarmPipeline { .. }
            | Ext::PrewarmCompute { .. }
            | Ext::ResolveHint { .. }
            | Ext::DepthBounds { .. }
            | Ext::VertexBufferSizes { .. }
            | Ext::SetTessShaders { .. }
            | Ext::SetStreamOutputTargets { .. }
            | Ext::SetStreamOutputTargets12 { .. }
            | Ext::DrawAuto
            | Ext::DrawIndirect { .. }
            | Ext::DrawIndexedIndirect { .. }
            | Ext::ViewSwizzle { .. }
            | Ext::BufferVa { .. }
            | Ext::CreateHeap { .. }
            | Ext::DescriptorHeap { .. }
            | Ext::HeapTables { .. }
            | Ext::ImportSurface { .. }
            | Ext::ShareTexture { .. }
            | Ext::OpenSharedTexture { .. }
            | Ext::GammaRamp { .. }
            | Ext::HdrOutput { .. }
    );
    (!free).then_some(Barrier::Encoder)
}

/// One frame of passes as the executor sees them, and the bound shader resources.
#[derive(Default)]
pub struct Graph {
    nodes: Vec<Node>,
    /// Shader resources bound to the render stages, by (stage, slot): their parents.
    bound: Vec<((u8, u32), u64)>,
    /// The last node is a pass still receiving draws.
    open: bool,
    overflow: bool,
    /// Summed outcomes of the strict model.
    pub strict: Outcome,
    /// Summed outcomes of the relaxed model.
    pub relaxed: Outcome,
}

impl Graph {
    pub fn new() -> Graph {
        Graph::default()
    }

    fn push(&mut self, n: Node) {
        if self.nodes.len() >= MAX_NODES {
            self.overflow = true;
            self.open = false;
            return;
        }
        self.nodes.push(n);
    }

    fn open_pass(&mut self) -> Option<&mut Pass> {
        if !self.open {
            return None;
        }
        match self.nodes.last_mut() {
            Some(Node::Pass(p)) => Some(p),
            _ => None,
        }
    }

    /// A render encoder opens on `atts`; its draws can read every bound shader resource.
    pub fn pass(&mut self, atts: &[Att]) {
        let mut atts: Vec<Att> = atts.to_vec();
        atts.sort_by_key(|a| a.slot);
        atts.dedup_by_key(|a| a.slot);
        let mut reads: Vec<u64> = self.bound.iter().map(|&(_, p)| p).collect();
        reads.sort_unstable();
        reads.dedup();
        let opaque = reads.len() > MAX_READS;
        self.push(Node::Pass(Pass {
            atts,
            reads,
            opaque,
        }));
        self.open = !self.overflow;
    }

    /// A render stage binds (`None`: unbinds) a shader resource of texture `parent`.
    pub fn srv(&mut self, stage: u8, slot: u32, parent: Option<u64>) {
        if slot >= MAX_SRV_SLOTS {
            return;
        }
        let key = (stage, slot);
        match (self.bound.iter().position(|&(k, _)| k == key), parent) {
            (Some(n), Some(p)) => self.bound[n].1 = p,
            (Some(n), None) => {
                self.bound.swap_remove(n);
            }
            (None, Some(p)) => self.bound.push((key, p)),
            (None, None) => {}
        }
        if let (Some(p), Some(pass)) = (parent, self.open_pass())
            && let Err(at) = pass.reads.binary_search(&p)
        {
            if pass.reads.len() >= MAX_READS {
                pass.opaque = true;
            } else {
                pass.reads.insert(at, p);
            }
        }
    }

    /// The open pass writes or reads memory the graph cannot name (UAVs, stream output,
    /// descriptor heaps).
    pub fn opaque(&mut self) {
        if let Some(p) = self.open_pass() {
            p.opaque = true;
        }
    }

    pub fn barrier(&mut self, b: Barrier) {
        self.open = false;
        if !matches!(self.nodes.last(), Some(Node::Barrier(x)) if *x == b) {
            self.push(Node::Barrier(b));
        }
    }

    /// The frame ended (a Present): plans it in both models and starts the next frame. The
    /// bound shader resources carry over (D3D bindings persist across frames).
    pub fn frame(&mut self) {
        if self.overflow {
            for o in [&mut self.strict, &mut self.relaxed] {
                o.frames += 1;
                o.overflowed += 1;
            }
        } else {
            self.strict.add(&plan(&self.nodes, WINDOW, false).1);
            self.relaxed.add(&plan(&self.nodes, WINDOW, true).1);
        }
        self.nodes.clear();
        self.open = false;
        self.overflow = false;
    }

    /// Takes the summed outcomes (strict, relaxed).
    pub fn take(&mut self) -> (Outcome, Outcome) {
        (
            core::mem::take(&mut self.strict),
            core::mem::take(&mut self.relaxed),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn att(parent: u64, slot: u8, load: LoadKind) -> Att {
        Att {
            parent,
            view: parent * 100 + u64::from(slot),
            slot,
            load,
            bytes: 1000 * parent,
        }
    }

    fn pass(atts: &[Att], reads: &[u64]) -> Node {
        let mut r = reads.to_vec();
        r.sort_unstable();
        r.dedup();
        Node::Pass(Pass {
            atts: atts.to_vec(),
            reads: r,
            opaque: false,
        })
    }

    #[test]
    fn a_b_a_merges_past_an_independent_pass() {
        let a = att(1, 0, LoadKind::Load);
        let b = att(2, 0, LoadKind::Load);
        let nodes = [pass(&[a], &[]), pass(&[b], &[7]), pass(&[a], &[])];
        let (m, o) = plan(&nodes, WINDOW, false);
        assert_eq!(m, [Merge { from: 0, into: 2 }]);
        assert_eq!((o.encoders, o.merges), (3, 1));
        assert_eq!(
            (o.loads, o.load_bytes, o.stores, o.store_bytes),
            (1, 1000, 1, 1000)
        );
    }

    #[test]
    fn a_dependent_pass_in_between_stops_the_merge() {
        let a = att(1, 0, LoadKind::Load);
        let b = att(2, 0, LoadKind::Load);
        // B samples A's target (a downsample): A's first draws stay before B
        let nodes = [pass(&[a], &[]), pass(&[b], &[1]), pass(&[a], &[2])];
        let (m, o) = plan(&nodes, WINDOW, false);
        assert!(m.is_empty());
        assert_eq!(o.stop_conflict, 2);
        // B writing what A's first pass reads conflicts too (a write after the read)
        let nodes = [pass(&[a], &[2]), pass(&[b], &[]), pass(&[a], &[])];
        assert!(plan(&nodes, WINDOW, false).0.is_empty());
    }

    #[test]
    fn shared_depth_conflicts_and_clear_loads_refuse() {
        let c1 = att(1, 0, LoadKind::Load);
        let c2 = att(2, 0, LoadKind::Load);
        let d = att(9, DEPTH_SLOT, LoadKind::Load);
        let nodes = [
            pass(&[c1, d], &[]),
            pass(&[c2, d], &[]),
            pass(&[c1, d], &[]),
        ];
        assert!(plan(&nodes, WINDOW, false).0.is_empty());
        let nodes = [pass(&[c1], &[]), pass(&[att(1, 0, LoadKind::Clear)], &[])];
        assert!(plan(&nodes, WINDOW, false).0.is_empty());
        // another view of the same texture is no merge, and a conflict
        let other = Att { view: 4242, ..c1 };
        let nodes = [pass(&[c1], &[]), pass(&[other], &[])];
        let (m, o) = plan(&nodes, WINDOW, false);
        assert!(m.is_empty());
        assert_eq!(o.stop_conflict, 1);
    }

    #[test]
    fn barriers_commits_and_the_window() {
        let a = att(1, 0, LoadKind::Load);
        let nodes = [
            pass(&[a], &[]),
            Node::Barrier(Barrier::Commit),
            pass(&[a], &[]),
        ];
        assert!(plan(&nodes, WINDOW, false).0.is_empty());
        let (m, o) = plan(&nodes, WINDOW, true);
        assert_eq!((m.len(), o.relaxed_only), (1, 1));
        let nodes = [
            pass(&[a], &[]),
            Node::Barrier(Barrier::Update),
            pass(&[a], &[]),
        ];
        assert!(plan(&nodes, WINDOW, false).0.is_empty());
        assert_eq!(plan(&nodes, WINDOW, true).1.merges, 1);
        let nodes = [
            pass(&[a], &[]),
            Node::Barrier(Barrier::Encoder),
            pass(&[a], &[]),
        ];
        assert_eq!(plan(&nodes, WINDOW, true).1.stop_barrier, 1);
        let mut nodes = vec![pass(&[a], &[])];
        for n in 0..3 {
            nodes.push(pass(&[att(10 + n, 0, LoadKind::Load)], &[]));
        }
        nodes.push(pass(&[a], &[]));
        assert!(plan(&nodes, 3, false).0.is_empty());
        assert_eq!(plan(&nodes, 4, false).0.len(), 1);
    }

    #[test]
    fn chains_keep_the_first_load_and_union_reads() {
        let a = att(1, 0, LoadKind::Clear);
        let al = att(1, 0, LoadKind::Load);
        let b = att(2, 0, LoadKind::Load);
        let nodes = [
            pass(&[a], &[5]),
            pass(&[b], &[]),
            pass(&[al], &[]),
            pass(&[b], &[]),
            pass(&[al], &[]),
        ];
        let (m, o) = plan(&nodes, WINDOW, false);
        assert_eq!(o.merges, 3);
        assert!(m.contains(&Merge { from: 2, into: 4 }));
        assert!(m.contains(&Merge { from: 0, into: 4 }));
        // both later A loads and the second B's load go: the merged A encoder clears
        assert_eq!(o.loads, 3);
        // J reads M's texture 5 and merges into the A at 3: M may not sink past that A to
        // its own later pass (J's draws, now at 3, would run before M's)
        let m = att(5, 0, LoadKind::Load);
        let nodes = [
            pass(&[m], &[]),
            pass(&[al], &[5]),
            pass(&[att(7, 0, LoadKind::Load)], &[]),
            pass(&[al], &[]),
            pass(&[m], &[]),
        ];
        let (m, o) = plan(&nodes, WINDOW, false);
        assert_eq!(m, [Merge { from: 1, into: 3 }]);
        assert_eq!(o.stop_conflict, 1);
    }

    #[test]
    fn graph_records_bound_reads_and_opaque_passes() {
        let mut g = Graph::new();
        let a = att(1, 0, LoadKind::Load);
        let b = att(2, 0, LoadKind::Load);
        g.srv(1, 0, Some(1));
        g.pass(&[b]);
        g.srv(1, 0, None);
        g.pass(&[a]);
        g.pass(&[b]);
        g.opaque();
        g.pass(&[a]);
        g.frame();
        let (i, x) = g.take();
        // the first B reads A's texture (bound before B opened); the second B is opaque:
        // nothing merges
        assert_eq!((i.frames, i.encoders, i.merges), (1, 4, 0));
        assert_eq!(x.merges, 0);
        g.pass(&[a]);
        g.pass(&[b]);
        g.pass(&[a]);
        g.barrier(Barrier::Commit);
        g.barrier(Barrier::Commit);
        g.frame();
        assert_eq!(g.take().0.merges, 1);
        // a read bound while a pass is open belongs to that pass
        g.pass(&[b]);
        g.srv(0, 3, Some(1));
        g.pass(&[a]);
        g.srv(0, 3, None);
        g.pass(&[b]);
        g.frame();
        let (i, _) = g.take();
        assert_eq!((i.merges, i.stop_conflict), (0, 1));
    }

    #[test]
    fn draws_and_bindings_are_not_barriers() {
        for c in [
            Ext::DrawAuto,
            Ext::DrawIndirect {
                buffer: 1,
                offset: 0,
            },
            Ext::DrawIndexedIndirect {
                buffer: 1,
                offset: 0,
            },
            Ext::SetStreamOutputTargets {
                buffers: [0; 4],
                offsets: [0; 4],
            },
            Ext::DepthBounds { min: 0.0, max: 1.0 },
        ] {
            assert_eq!(ext_barrier(&c), None, "{c:?}");
        }
        assert_eq!(
            ext_barrier(&Ext::CopyResource { dst: 1, src: 2 }),
            Some(Barrier::Encoder)
        );
        assert_eq!(ext_barrier(&Ext::Discard { id: 1 }), Some(Barrier::Encoder));
        assert_eq!(
            ext_barrier(&Ext::BufferMemory {
                buffer: 1,
                addr: 0,
                len: 4
            }),
            Some(Barrier::Update)
        );
        assert_eq!(core_barrier(&Cmd::EndPass), None);
    }

    /// A small deterministic generator (no rand dependency).
    struct Gen(u64);
    impl Gen {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// The test's own dependency rule, written apart from [`conflict`]: either pass opaque, or a
    /// texture one pass attaches is attached or read by the other.
    fn depends(a: &Pass, b: &Pass) -> bool {
        let touches =
            |x: &Pass, t: u64| x.atts.iter().any(|q| q.parent == t) || x.reads.contains(&t);
        a.opaque
            || b.opaque
            || a.atts.iter().any(|q| touches(b, q.parent))
            || b.atts.iter().any(|q| touches(a, q.parent))
    }

    #[test]
    fn the_scan_is_bounded_by_nodes_visited() {
        let a = att(1, 0, LoadKind::Load);
        let mut nodes = vec![pass(&[a], &[])];
        for k in 0..WINDOW * SCAN_PER_WINDOW {
            nodes.push(Node::Barrier(if k % 2 == 0 {
                Barrier::Commit
            } else {
                Barrier::Update
            }));
        }
        nodes.push(pass(&[a], &[]));
        let (m, o) = plan(&nodes, WINDOW, true);
        assert_eq!((m.len(), o.stop_window), (0, 1));
        nodes.remove(1);
        assert_eq!(plan(&nodes, WINDOW, true).0.len(), 1);
    }

    #[test]
    fn slots_past_the_limit_are_ignored() {
        let mut g = Graph::new();
        g.srv(1, MAX_SRV_SLOTS, Some(5));
        g.srv(1, u32::MAX, Some(6));
        g.pass(&[att(1, 0, LoadKind::Load)]);
        assert!(g.bound.is_empty());
    }

    /// Every plan keeps conflicting passes in order, never moves a pass across a barrier it
    /// may not cross, and merges only matching passes.
    #[test]
    fn random_frames_keep_every_dependency() {
        let mut g = Gen(0x9e37_79b9_7f4a_7c15);
        let mut merged_any = 0;
        for round in 0..4000 {
            let n = 2 + g.below(24) as usize;
            let textures = 2 + g.below(6);
            let mut nodes = Vec::new();
            for _ in 0..n {
                match g.below(13) {
                    0 => nodes.push(Node::Barrier(Barrier::Encoder)),
                    1 => nodes.push(Node::Barrier(Barrier::Commit)),
                    2 => nodes.push(Node::Barrier(Barrier::Update)),
                    _ => {
                        let mut atts = Vec::new();
                        for s in 0..1 + g.below(2) {
                            let t = 1 + g.below(textures);
                            let load = match g.below(5) {
                                0 => LoadKind::Clear,
                                1 => LoadKind::DontCare,
                                _ => LoadKind::Load,
                            };
                            atts.push(att(t, s as u8, load));
                        }
                        let reads: Vec<u64> =
                            (0..g.below(3)).map(|_| 1 + g.below(textures)).collect();
                        let mut p = pass(&atts, &reads);
                        if g.below(20) == 0
                            && let Node::Pass(q) = &mut p
                        {
                            q.opaque = true;
                        }
                        nodes.push(p);
                    }
                }
            }
            for cross in [false, true] {
                let window = 1 + g.below(8) as usize;
                let (merges, o) = plan(&nodes, window, cross);
                assert_eq!(o.merges as usize, merges.len(), "round {round}");
                merged_any += merges.len();
                // where each original node runs: (host node, original index)
                let mut host: Vec<usize> = (0..nodes.len()).collect();
                for m in &merges {
                    let (Node::Pass(a), Node::Pass(b)) = (&nodes[m.from], &nodes[m.into]) else {
                        panic!("round {round}: a merge names a barrier");
                    };
                    assert!(m.from < m.into && !a.opaque && !b.opaque, "round {round}");
                    assert_eq!(a.atts.len(), b.atts.len(), "round {round}");
                    assert!(
                        host[m.into] == m.into,
                        "round {round}: merged into a merged pass"
                    );
                    host[m.from] = m.into;
                }
                for x in 0..nodes.len() {
                    let mut h = host[x];
                    while host[h] != h {
                        h = host[h];
                    }
                    host[x] = h;
                }
                let pos = |x: usize| (host[x], x);
                for x in 0..nodes.len() {
                    for y in x + 1..nodes.len() {
                        let (Node::Pass(a), Node::Pass(b)) = (&nodes[x], &nodes[y]) else {
                            continue;
                        };
                        let blocked = nodes[x + 1..y].iter().any(|n| match n {
                            Node::Barrier(Barrier::Encoder) => true,
                            Node::Barrier(_) => !cross,
                            Node::Pass(_) => false,
                        });
                        if depends(a, b) || blocked {
                            assert!(
                                pos(x) < pos(y),
                                "round {round} cross {cross}: {x} and {y} swapped"
                            );
                        }
                    }
                    for (b, n) in nodes.iter().enumerate().take(host[x]).skip(x + 1) {
                        if let Node::Barrier(k) = n {
                            assert!(
                                *k != Barrier::Encoder && cross,
                                "round {round}: {x} past {b}"
                            );
                        }
                    }
                }
            }
        }
        assert!(
            merged_any > 500,
            "the generator must exercise merges: {merged_any}"
        );
    }
}
