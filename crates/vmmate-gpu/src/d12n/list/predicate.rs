//! Predication (plan §5 "SetPredication", §13.1 H1).
//!
//! D3D12 skips predicated draws, dispatches and ExecuteIndirect calls while the 64-bit value at
//! the predicate's offset is zero (`EQUAL_ZERO`) or not zero (`NOT_EQUAL_ZERO`). Here they
//! become indirect calls whose arguments a hand-written kernel ([`PREDICATE_MSL`], no loops)
//! writes: the original arguments, or zeros when the predicate skips. The value is read where
//! the list sets predication, as the replay reads it (vmmate-d3d list.rs `set_predication`):
//!
//! - At SetPredication, the arguments of every direct draw and dispatch up to the next
//!   SetPredication go into data-page slots (20 bytes, the largest argument struct), and one
//!   kernel dispatch per [`CHUNK`] slots zeroes them in place if the predicate skips.
//! - A predicated ExecuteIndirect copies its arguments (which may be written after
//!   SetPredication) into slots through the same kernel just before it.
//!
//! The kernel runs in a compute encoder, after an encoder barrier against the encoder's earlier
//! work (e.g. the copy that resolved the predicate) and before one against the indirect reads
//! that follow in the encoder; render passes that read the slots open with the H1 queue
//! barrier. These barriers are ours and are never elided, in any barrier mode. A kernel for a
//! record inside a pass would split it (an attachment store and reload per predicated
//! object), so before a render encoder opens [`Lst::hoist_predicates`] runs the kernels of the
//! records it will cover ahead, in one compute encoder, unless a barrier among those records
//! names the predicate or argument buffer (then that record splits the pass as before). Predicated clears, copies and resolves go to the replay
//! ([`super::Cause::PredicatedClear`], [`super::Cause::PredicatedCopy`]).

use std::collections::BTreeMap;

use super::super::enc::{Enc12, Stages, Visibility};
use super::super::reg::{IndirectKind, Obj12};
use super::super::root::DataPages;
use super::ahead::Rec;
use super::{Cause, Hooks12, ListFail, Lst, Open};

/// The kernel's entry point in [`PREDICATE_MSL`].
pub(crate) const PREDICATE_ENTRY: &str = "vmm_predicate";
/// Threads per threadgroup it is dispatched with.
pub(crate) const PREDICATE_THREADS: u32 = 64;

/// The predicate kernel (the executor builds it once per device into
/// [`super::super::reg::Kernels12::predicate`]). Buffers 2-5 of the compute table: the predicate
/// value, the source arguments, the destination slots and the parameters; the list encoder's
/// own bindings (root record 0, heaps 1) stay untouched. Thread i copies command i's `words`
/// words (3 to 5, the rest are zero) from `src + i × stride` to slot i, or zeros them.
pub(crate) const PREDICATE_MSL: &str = "#include <metal_stdlib>
using namespace metal;

struct PredParams {
    uint op;
    uint count;
    uint words;
    uint stride;
};

kernel void vmm_predicate(device const uint *value [[buffer(2)]],
                          device const uint *src [[buffer(3)]],
                          device uint *dst [[buffer(4)]],
                          constant PredParams &p [[buffer(5)]],
                          uint i [[thread_position_in_grid]]) {
    if (i >= p.count) {
        return;
    }
    bool zero = (value[0] | value[1]) == 0u;
    bool skip = (p.op == 0u) == zero;
    device const uint *s = src + i * p.stride;
    uint a0 = s[0];
    uint a1 = s[1];
    uint a2 = s[2];
    uint a3 = 0u;
    uint a4 = 0u;
    if (p.words > 3u) {
        a3 = s[3];
    }
    if (p.words > 4u) {
        a4 = s[4];
    }
    device uint *d = dst + i * 5u;
    d[0] = skip ? 0u : a0;
    d[1] = skip ? 0u : a1;
    d[2] = skip ? 0u : a2;
    d[3] = skip ? 0u : a3;
    d[4] = skip ? 0u : a4;
}
";

/// Compute-table indices of the kernel's buffers.
const VALUE: u32 = 2;
const SRC: u32 = 3;
const DST: u32 = 4;
const PARAMS: u32 = 5;

/// Words and bytes of one argument slot (DrawIndexed's 5 words; the others use 3 or 4).
const SLOT_WORDS: u32 = 5;
const SLOT: u64 = 20;
/// Slots per data-page record and kernel dispatch (40 KiB of a 64 KiB page).
const CHUNK: usize = 2048;

/// A predication region: from a SetPredication to the next one or the list end.
pub(super) struct Region {
    /// Metal address of the 64-bit predicate value.
    value: u64,
    op: u32,
    /// One slot block per [`CHUNK`] direct draws and dispatches of the region, in record order.
    blocks: Vec<u64>,
    next: usize,
    len: usize,
}

impl Region {
    /// The kernel dispatches that fill its slots in place, one per block.
    fn runs(&self) -> Vec<Run> {
        self.blocks
            .iter()
            .enumerate()
            .map(|(i, &block)| Run {
                value: self.value,
                op: self.op,
                src: block,
                stride: SLOT_WORDS,
                words: SLOT_WORDS,
                n: (self.len - i * CHUNK).min(CHUNK) as u32,
                dst: block,
            })
            .collect()
    }
}

/// One kernel dispatch (see [`PREDICATE_MSL`]): `n` commands of `words` words, `stride` words
/// apart from Metal address `src`, into slots at `dst`.
#[derive(Clone, Copy)]
struct Run {
    value: u64,
    op: u32,
    src: u64,
    stride: u32,
    words: u32,
    n: u32,
    dst: u64,
}

/// A kernel that ran ahead, before the render encoder covering its record opened
/// ([`Lst::hoist_predicates`]).
enum Ahead {
    /// A SetPredication's region.
    Region(Region),
    /// A predicated ExecuteIndirect's argument slots, with the kind and command count they were
    /// filled for (the live record must still name both).
    Args(u64, IndirectKind, u64),
}

/// A list's predication state.
#[derive(Default)]
pub(super) struct Pred {
    /// The region set now.
    region: Option<Region>,
    /// Kernels that ran ahead, by record index (a map: a hoist covers up to a pass's records,
    /// each looked up once).
    ahead: BTreeMap<usize, Ahead>,
}

impl Pred {
    fn take(&mut self, at: usize) -> Option<Ahead> {
        self.ahead.remove(&at)
    }

    fn get(&self, at: usize) -> Option<&Ahead> {
        self.ahead.get(&at)
    }
}

/// Whether a predicated ExecuteIndirect of up to `max` commands `stride` bytes apart fits one
/// kernel dispatch: at most [`CHUNK`] commands, every word offset within the kernel's 32-bit
/// index. Checked on `max` (a close-shape field), never on how many fit in the buffer (that
/// follows the argument offset, an immediate), so a check and the execute agree.
fn args_fit(max: u32, stride: u64) -> bool {
    u64::from(max) <= CHUNK as u64
        && u64::from(max.saturating_sub(1)).saturating_mul(stride / 4) <= u64::from(u32::MAX)
}

/// A direct draw's or dispatch's arguments in Metal's (and D3D12's) indirect layout.
fn args_of(r: &Rec) -> Option<[u32; 5]> {
    match r {
        Rec::Draw(a) | Rec::Dispatch(a) => Some(*a),
        _ => None,
    }
}

impl<E: Enc12, P: DataPages, H: Hooks12> Lst<'_, E, P, H> {
    /// Predication is set now: clears and copies go to the replay (checked again at the record,
    /// since the scan's walk is not the encoder's).
    pub(super) fn predicated(&self) -> bool {
        self.pred.region.is_some()
    }

    /// SetPredication (`buffer` 0: off). Writes the region's direct arguments and runs the
    /// kernel over them, unless it ran ahead.
    pub(super) fn set_predicate(
        &mut self,
        buffer: u32,
        offset: u64,
        op: u32,
    ) -> Result<(), ListFail> {
        self.pred.region = None;
        if buffer == 0 {
            return Ok(());
        }
        if let Some(Ahead::Region(r)) = self.pred.take(self.at) {
            self.pred.region = Some(r);
            return Ok(());
        }
        let value = self.predicate_value(buffer, offset, op)?;
        let r = self.region_at(self.at, value, op)?;
        self.kernels(&r.runs(), false)?;
        self.pred.region = Some(r);
        Ok(())
    }

    /// The Metal address of a SetPredication's 64-bit value, checked.
    fn predicate_value(&mut self, buffer: u32, offset: u64, op: u32) -> Result<u64, ListFail> {
        if op > 1 {
            return Err(ListFail::Malformed("predication op"));
        }
        let o = self.buffer(buffer)?;
        let Obj12::Buffer(b) = &*o else {
            return Err(ListFail::Missing(buffer));
        };
        if !offset.is_multiple_of(8) || offset.checked_add(8).is_none_or(|e| e > b.len) {
            return Err(ListFail::Malformed("predicate outside its buffer"));
        }
        Ok(b.addr + offset)
    }

    /// The region a SetPredication at record `at` starts, its direct arguments written into slot
    /// blocks (the kernel has not run over them yet).
    fn region_at(&mut self, at: usize, value: u64, op: u32) -> Result<Region, ListFail> {
        let args: Vec<[u32; 5]> = self
            .recs
            .iter()
            .skip(at + 1)
            .take_while(|r| !matches!(r, Rec::Predicate { .. }))
            .filter_map(args_of)
            .collect();
        let mut blocks = Vec::new();
        for chunk in args.chunks(CHUNK) {
            let bytes: Vec<u8> = chunk
                .iter()
                .flatten()
                .flat_map(|w| w.to_le_bytes())
                .collect();
            let block = self
                .pages
                .pages
                .write(&bytes, 16)
                .ok_or(ListFail::Metal("data pages"))?;
            blocks.push(block);
        }
        Ok(Region {
            value,
            op,
            blocks,
            next: 0,
            len: args.len(),
        })
    }

    /// The slot of the next direct draw or dispatch while predication is set (None: not set).
    pub(super) fn pred_slot(&mut self) -> Result<Option<u64>, ListFail> {
        let Some(r) = &mut self.pred.region else {
            return Ok(None);
        };
        let k = r.next;
        if k >= r.len {
            return Err(ListFail::Malformed("predication region"));
        }
        r.next += 1;
        Ok(Some(r.blocks[k / CHUNK] + (k % CHUNK) as u64 * SLOT))
    }

    /// The arguments an ExecuteIndirect of `n` of its `max` commands (`size` bytes, `stride` apart, at Metal
    /// address `args`) reads: its own, or slots the kernel filled while predication is set.
    pub(super) fn predicated_args(
        &mut self,
        kind: IndirectKind,
        args: u64,
        stride: u64,
        size: u64,
        n: u64,
        max: u32,
    ) -> Result<(u64, u64), ListFail> {
        let Some(r) = &self.pred.region else {
            return Ok((args, stride));
        };
        if !args_fit(max, stride) {
            return Err(ListFail::Fallback(Cause::IndirectMax));
        }
        if n == 0 {
            return Ok((args, stride));
        }
        let (value, op) = (r.value, r.op);
        if let Some(Ahead::Args(block, k, m)) = self.pred.take(self.at) {
            if (k, m) != (kind, n) {
                return Err(ListFail::Malformed(
                    "indirect record changed after its predicate pass",
                ));
            }
            return Ok((block, SLOT));
        }
        let run = self.args_run(value, op, args, stride, size, n)?;
        self.kernels(&[run], false)?;
        Ok((run.dst, SLOT))
    }

    /// The kernel dispatch that copies a predicated ExecuteIndirect's `n` commands into new
    /// slots, checked: at most [`CHUNK`] commands, 4-byte aligned, and every command's word
    /// offset within the kernel's 32-bit index.
    fn args_run(
        &mut self,
        value: u64,
        op: u32,
        args: u64,
        stride: u64,
        size: u64,
        n: u64,
    ) -> Result<Run, ListFail> {
        if n > CHUNK as u64 {
            return Err(ListFail::Fallback(Cause::IndirectMax));
        }
        if !args.is_multiple_of(4) || !stride.is_multiple_of(4) {
            return Err(ListFail::Malformed("indirect arguments not 4-byte aligned"));
        }
        if (n - 1).saturating_mul(stride / 4) > u64::from(u32::MAX) {
            return Err(ListFail::Fallback(Cause::IndirectMax));
        }
        let dst = self
            .pages
            .pages
            .write(&vec![0; n as usize * SLOT as usize], 16)
            .ok_or(ListFail::Metal("data pages"))?;
        Ok(Run {
            value,
            op,
            src: args,
            stride: (stride / 4) as u32,
            words: (size / 4) as u32,
            n: n as u32,
            dst,
        })
    }

    /// Before a render encoder opens (not one that resumes): runs, in one compute encoder, the
    /// kernels of the SetPredication and predicated ExecuteIndirect records the encoder is
    /// expected to cover, so that they do not split its pass (each split stores and reloads
    /// every attachment). D3D12 reads the predicate at SetPredication and the arguments at
    /// ExecuteIndirect, from a buffer in the PREDICATION or INDIRECT_ARGUMENT state, so nothing
    /// writes it in between without a barrier naming it (or every resource). The scan stops at
    /// such a record whose buffer a barrier it passed names (that record splits the pass as
    /// before), and at any record that ends the encoder (other targets, a clear, discard, copy,
    /// resolve, dispatch, BeginQuery or a barrier that splits the pass), where the next
    /// encoder scans again. The kernels go into the open compute encoder, if any.
    pub(super) fn hoist_predicates(&mut self) -> Result<(), ListFail> {
        if self.reg.kernels().is_none() {
            return Ok(());
        }
        let mut active = self.pred.region.as_ref().map(|r| (r.value, r.op));
        let mut touched: Vec<u32> = Vec::new();
        let mut every = false;
        let mut runs = Vec::new();
        for j in self.at + 1..self.recs.len() {
            match self.recs.get(j) {
                Some(Rec::Predicate { buffer: 0, .. }) => active = None,
                Some(&Rec::Predicate { buffer, offset, op }) => {
                    if let Some(Ahead::Region(r)) = self.pred.get(j) {
                        active = Some((r.value, r.op));
                        continue;
                    }
                    if every || touched.contains(&buffer) {
                        break;
                    }
                    let Ok(value) = self.predicate_value(buffer, offset, op) else {
                        break;
                    };
                    let r = self.region_at(j, value, op)?;
                    runs.extend(r.runs());
                    active = Some((value, op));
                    self.pred.ahead.insert(j, Ahead::Region(r));
                }
                Some(&Rec::Indirect {
                    kind,
                    stride,
                    max,
                    args: args_id,
                    args_offset,
                }) => {
                    if kind == IndirectKind::Dispatch {
                        break;
                    }
                    let Ok((args, stride, size, n)) =
                        self.indirect_args(kind, stride, max, args_id, args_offset)
                    else {
                        break;
                    };
                    let Some((value, op)) = active else {
                        continue;
                    };
                    if !args_fit(max, stride) {
                        break;
                    }
                    if n == 0 || self.pred.get(j).is_some() {
                        continue;
                    }
                    if every || touched.contains(&args_id) {
                        break;
                    }
                    let Ok(run) = self.args_run(value, op, args, stride, size, n) else {
                        break;
                    };
                    runs.push(run);
                    self.pred.ahead.insert(j, Ahead::Args(run.dst, kind, n));
                }
                Some(Rec::Barrier {
                    splits,
                    every: all,
                    res,
                }) => {
                    if *splits {
                        break;
                    }
                    every |= *all;
                    touched.extend(res);
                }
                Some(Rec::Targets { rtvs, dsv }) => {
                    if *rtvs != self.rtvs || *dsv != self.dsv {
                        break;
                    }
                }
                Some(Rec::Draw(_) | Rec::EndQuery | Rec::Inert) => {}
                _ => break,
            }
        }
        self.kernels(&runs, true)
    }

    /// The kernel dispatches `runs` in one compute encoder: after an encoder barrier against the
    /// encoder's earlier work, and (unless `ahead`) before one against the indirect reads that
    /// follow in it. Kernels that ran `ahead` end their encoder before the render encoder that
    /// reads their slots opens with the H1 queue barrier.
    fn kernels(&mut self, runs: &[Run], ahead: bool) -> Result<(), ListFail> {
        if runs.is_empty() {
            return Ok(());
        }
        let reg = self.reg;
        let Some(k) = reg.kernels() else {
            return Err(ListFail::Fallback(Cause::Predication));
        };
        let mut params = Vec::with_capacity(runs.len());
        for r in runs {
            let bytes: Vec<u8> = [r.op, r.n, r.words, r.stride]
                .iter()
                .flat_map(|w| w.to_le_bytes())
                .collect();
            params.push(
                self.pages
                    .pages
                    .write(&bytes, 16)
                    .ok_or(ListFail::Metal("data pages"))?,
            );
        }
        let was_open = matches!(self.open, Open::Compute);
        self.ensure_compute()?;
        if was_open {
            self.enc
                .encoder_barrier(Stages::COMPUTE, Stages::DISPATCH, Visibility::DEVICE);
            self.stats.encoder_barriers += 1;
        }
        self.enc.set_compute_pso(&k.predicate);
        self.compute_pso_applied = None;
        for (r, p) in runs.iter().zip(params) {
            self.enc.set_address(VALUE, r.value);
            self.enc.set_address(SRC, r.src);
            self.enc.set_address(DST, r.dst);
            self.enc.set_address(PARAMS, p);
            self.enc.dispatch(
                [r.n.div_ceil(PREDICATE_THREADS), 1, 1],
                [PREDICATE_THREADS, 1, 1],
            );
        }
        if !ahead {
            self.enc
                .encoder_barrier(Stages::DISPATCH, Stages::COMPUTE, Visibility::DEVICE);
            self.stats.encoder_barriers += 1;
        }
        Ok(())
    }
}
