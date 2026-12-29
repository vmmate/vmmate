//! A list's look-ahead copy for S5: what [`super::query`] and [`super::predicate`]
//! read of later records (the next occlusion query's heap, a predication region's direct
//! arguments, the records a hoisted predicate kernel covers).
//!
//! A list arrives as a [`Cmds`] source that is read in order, possibly in place in the
//! producer's arena, so the encode pass cannot index ahead. [`Recs::of`] reads the list once
//! more, before the encode pass, and keeps one [`Rec`] per record with the fields the look-ahead
//! needs and a digest of the whole record. The encode pass checks every record against its
//! digest ([`Recs::check`]): a record that changed between the passes (a producer write)
//! fails the list ([`ListFail::Malformed`]) instead of being encoded with stale look-ahead. Lists
//! without predication or occlusion queries skip this walk ([`super::Scan::ahead`]).

use vmmate_gpucmd::cmd12::{Cmd12, Shape};
use vmmate_gpucmd::wire::Sink;

use super::super::barrier::{Bar, BarrierMode, batch_masks, batch_resources, splits_pass};
use super::super::reg::IndirectKind;
use super::{Cmds, ListFail, indirect_kind, query};

/// What the look-ahead needs of one record.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Rec {
    /// State only: encodes nothing ([`super::suspend::inert`]).
    Inert,
    /// A direct draw, indexed draw or mesh dispatch: its arguments in Metal's (and D3D12's)
    /// indirect layout.
    Draw([u32; 5]),
    /// A direct dispatch and its arguments.
    Dispatch([u32; 5]),
    Predicate {
        buffer: u32,
        offset: u64,
        op: u32,
    },
    /// An ExecuteIndirect of a one-argument signature without a count buffer.
    Indirect {
        kind: IndirectKind,
        stride: u32,
        max: u32,
        args: u32,
        args_offset: u64,
    },
    /// A legacy barrier record: whether it splits a pass (in the list's barrier mode), whether
    /// it reaches every resource (aliasing, or a UAV barrier on all), and the resources it names.
    Barrier {
        splits: bool,
        every: bool,
        res: Vec<u32>,
    },
    Targets {
        rtvs: Vec<u32>,
        dsv: u32,
    },
    /// An occlusion BeginQuery.
    BeginQuery {
        heap: u32,
        index: u32,
    },
    EndQuery,
    ResolveQuery {
        heap: u32,
        first: u32,
        count: u32,
    },
    /// Anything else.
    Other,
}

impl Rec {
    fn of(c: &Cmd12<'_>, mode: BarrierMode) -> Rec {
        match *c {
            Cmd12::SetPso { .. }
            | Cmd12::SetRootSig { .. }
            | Cmd12::RootConsts { .. }
            | Cmd12::RootView { .. }
            | Cmd12::RootTable { .. }
            | Cmd12::SetHeaps { .. }
            | Cmd12::Topology(_)
            | Cmd12::VertexBuffers { .. }
            | Cmd12::IndexBuffer { .. }
            | Cmd12::Viewports(_)
            | Cmd12::Scissors(_)
            | Cmd12::BlendFactor(_)
            | Cmd12::StencilRef(_)
            | Cmd12::DepthBounds { .. } => Rec::Inert,
            Cmd12::Draw {
                vertices,
                instances,
                first_vertex,
                first_instance,
            } => Rec::Draw([vertices, instances, first_vertex, first_instance, 0]),
            Cmd12::DrawIndexed {
                indices,
                instances,
                first_index,
                base_vertex,
                first_instance,
            } => Rec::Draw([
                indices,
                instances,
                first_index,
                base_vertex as u32,
                first_instance,
            ]),
            Cmd12::DispatchMesh { x, y, z } => Rec::Draw([x, y, z, 0, 0]),
            Cmd12::Dispatch { x, y, z } => Rec::Dispatch([x, y, z, 0, 0]),
            Cmd12::Predicate { buffer, offset, op } => Rec::Predicate { buffer, offset, op },
            Cmd12::ExecuteIndirect {
                stride,
                max,
                args,
                args_offset,
                count: 0,
                ref sig,
                ..
            } => Rec::Indirect {
                kind: indirect_kind(sig),
                stride,
                max,
                args,
                args_offset,
            },
            Cmd12::Barriers(batch) => {
                let mut bars = Vec::new();
                for b in batch.iter() {
                    match Bar::of(&b) {
                        Ok(Some(b)) => bars.push(b),
                        Ok(None) => {}
                        Err(_) => return Rec::Other,
                    }
                }
                let (after, before) = batch_masks(mode, &bars);
                let res: Vec<u32> = batch_resources(&bars).collect();
                Rec::Barrier {
                    splits: !bars.is_empty() && splits_pass(after, before),
                    every: res.contains(&0)
                        || bars.iter().any(|b| matches!(b, Bar::Aliasing { .. })),
                    res: res.into_iter().filter(|&r| r != 0).collect(),
                }
            }
            Cmd12::Targets { rtvs, dsv, .. } => Rec::Targets {
                rtvs: rtvs.iter().collect(),
                dsv,
            },
            Cmd12::BeginQuery { heap, kind, index } if query::occlusion(kind) => {
                Rec::BeginQuery { heap, index }
            }
            Cmd12::EndQuery { .. } => Rec::EndQuery,
            Cmd12::ResolveQuery {
                heap, first, count, ..
            } => Rec::ResolveQuery { heap, first, count },
            _ => Rec::Other,
        }
    }
}

/// A digest of a whole record (opcode and payload).
fn digest(c: &Cmd12<'_>) -> u64 {
    let mut s = Shape::default();
    s.u32(u32::from(c.opcode()));
    c.encode_payload(&mut s);
    s.0
}

/// Whether the encode pass of `c` reads the look-ahead.
fn needs_ahead(c: &Cmd12<'_>) -> bool {
    match *c {
        Cmd12::Predicate { buffer, .. } => buffer != 0,
        Cmd12::BeginQuery { kind, .. } => query::occlusion(kind),
        _ => false,
    }
}

/// A list's look-ahead copy (see the module docs); empty when the list needs none.
#[derive(Default)]
pub(super) struct Recs {
    recs: Vec<(Rec, u64)>,
    built: bool,
}

impl Recs {
    /// Reads every record of `cmds` into its [`Rec`] and digest.
    pub(super) fn of(cmds: &mut (impl Cmds + ?Sized), mode: BarrierMode) -> Result<Recs, ListFail> {
        let mut recs = Vec::new();
        cmds.each(&mut |c| {
            recs.push((Rec::of(c, mode), digest(c)));
            Ok(())
        })?;
        Ok(Recs { recs, built: true })
    }

    pub(super) fn len(&self) -> usize {
        self.recs.len()
    }

    pub(super) fn get(&self, at: usize) -> Option<&Rec> {
        self.recs.get(at).map(|r| &r.0)
    }

    pub(super) fn iter(&self) -> impl DoubleEndedIterator<Item = &Rec> + ExactSizeIterator {
        self.recs.iter().map(|r| &r.0)
    }

    /// The encode pass reached record `at`, `c`: it must be the record this copy was made of
    /// (or, without a copy, one that needs none).
    pub(super) fn check(&self, at: usize, c: &Cmd12<'_>) -> Result<(), ListFail> {
        let same = if self.built {
            self.recs.get(at).is_some_and(|r| r.1 == digest(c))
        } else {
            !needs_ahead(c)
        };
        if same {
            Ok(())
        } else {
            Err(ListFail::Malformed("list changed between its passes"))
        }
    }

    /// The encode pass read `n` records in all.
    pub(super) fn check_len(&self, n: usize) -> Result<(), ListFail> {
        if self.built && n != self.recs.len() {
            return Err(ListFail::Malformed("list changed between its passes"));
        }
        Ok(())
    }
}
