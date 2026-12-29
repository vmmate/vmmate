//! Queries on the native path (plan §5 "Queries", §13.1 H1).
//!
//! A query heap's executor id is the buffer that holds its results, 8 bytes per query (S2).
//!
//! - **Occlusion**: the heap's buffer is the render pass's visibility result buffer, in
//!   `Accumulate` mode, so a query that spans a pass split keeps counting. BeginQuery sets
//!   `setVisibilityResultMode:offset:` Counting at index × 8 and EndQuery sets Disabled. Binary
//!   queries count too: Boolean mode in an accumulating buffer can leave 2 after a pass split,
//!   and Metal promises only "non-zero", so ResolveQueryData of a binary query runs
//!   [`QUERY_MSL`] (`min(v, 1)` per query, no loop) instead of the copy. The offset stays at
//!   or below 65528 bytes (index 8191), ANGLE's `limitMaxVisibilityQueryOffset` cap for an
//!   Apple-silicon driver bug (Metal's own limit is 262136); a higher index goes to the replay
//!   ([`Cause::QueryOffset`]). A query's slot is zeroed before its first pass: once at the list
//!   start for every slot whose first query record in the list is its BeginQuery (one compute
//!   encoder of fills), otherwise at its BeginQuery (a pass split). A pass takes the heap of the
//!   query counting, else of the list's next occlusion BeginQuery; a BeginQuery on another heap
//!   than the open pass's splits the pass. One occlusion query counts at a time.
//! - **Timestamps**: written into the job's counter heap ([`Enc12::timestamp`], Precise
//!   granularity: D3D12's EndQuery(TIMESTAMP) comes after all earlier work; in a render encoder
//!   or at the command-buffer level, never in a compute encoder, see `stamp`) and resolved into
//!   the heap's buffer (`resolveCounterHeap`, consecutive entries in one call) before a
//!   ResolveQueryData that reads them and at the list end. Metal does not order a resolve after
//!   the timestamp writes (MTL4CommandBuffer.h: "synchronize this stage"), so each resolve
//!   follows a compute encoder, opened after the timestamps, that updates the job's stamp fence
//!   ([`Enc12::stamp_fence`]), and waits for it.
//! - **One resolve per command buffer**: only the first `resolveCounterHeap` of a command
//!   buffer takes effect; every later one returns and writes nothing, into any buffer (probe
//!   mtl4probe::k, 2026-11-26, M2, validation on; a resolve in a later command buffer of the same
//!   commit works, probe j d). So a resolve after the first ends the command buffer and the list
//!   continues in a new one of the same job (one commit), behind [`ONE_RESOLVE_PER_BUFFER`];
//!   a split while a pass is suspended goes to the replay ([`Cause::SuspendQuery`]).
//! - **Units**: the front reports the replay's rate through GetTimestampFrequency (raw
//!   `sampleTimestamps`-domain values, 1 GHz on M2, docs/designs/gpu-timestamps.md §5), and the
//!   counter heap ticks at the device's `Device::timestamp_frequency` (24 MHz on M2) in the same
//!   epoch (probe 2026-11-27). So right after each counter heap resolve, [`TICKS_ENTRY`] scales
//!   the resolved entries in place in the heap's buffer by the job's exact ratio ([`tick_ratio`],
//!   125/3 on M2; [`Enc12::stamp_scale`]): the heap's buffer only ever holds the front's unit,
//!   whichever list (native or replayed) resolves it later. The executor gives a job a counter
//!   heap only through `mtl4::timestamp_heap` (the ratio reduces to 32-bit terms, 8-byte
//!   entries) after the activation bracket passed; otherwise timestamps go to the replay
//!   ([`Cause::TimestampHeap`]).
//! - **ResolveQueryData** is a GPU copy from the heap's buffer. The queue barrier at every
//!   encoder open (H1) orders it after the visibility results and counter-heap resolves of
//!   earlier encoders; our zero fills carry their own encoder barriers (never elided).

use std::collections::HashSet;
use std::sync::Arc;

use super::super::d3d::query_kind;
use super::super::enc::{Backend12, Enc12, PassDesc, Stages, VisMode, Visibility};
use super::super::reg::Obj12;
use super::super::root::DataPages;
use super::ahead::Rec;
use super::{Cause, Hooks12, ListFail, Lst, Open};

/// Bytes of one query result.
const RESULT: u64 = 8;
/// Whether a counter heap resolve after the first in a command buffer starts a new one (see
/// the module docs). The one gate for the split: mtl4probe::k runs with validation on and off
/// to tell a driver fact from a debug-layer effect.
const ONE_RESOLVE_PER_BUFFER: bool = true;

/// The highest visibility result offset (ANGLE `limitMaxVisibilityQueryOffset`).
const MAX_VIS_OFFSET: u64 = 65528;

/// The binary-query resolve kernel's entry point in [`QUERY_MSL`].
pub(crate) const BINARY_ENTRY: &str = "vmm_binary";
/// Threads per threadgroup it is dispatched with.
pub(crate) const BINARY_THREADS: u32 = 64;

/// The query kernels (the executor builds them once per device into
/// [`super::super::reg::Kernels12`]), one thread per query, no loop. `vmm_binary`: buffers 2-4
/// of the compute table are the heap's results from the first query, the destination and the
/// query count; thread i writes 1 to destination i if result i is not zero, else 0.
/// `vmm_ticks` ([`TICKS_ENTRY`]): buffer 2 the resolved entries, buffer 4 (count, num, den, 0);
/// thread i scales entry i as [`scale_ticks`].
pub(crate) const QUERY_MSL: &str = "#include <metal_stdlib>
using namespace metal;

kernel void vmm_binary(device const ulong *src [[buffer(2)]],
                       device ulong *dst [[buffer(3)]],
                       constant uint &count [[buffer(4)]],
                       uint i [[thread_position_in_grid]]) {
    if (i >= count) {
        return;
    }
    dst[i] = src[i] != 0ul ? 1ul : 0ul;
}

kernel void vmm_ticks(device ulong *t [[buffer(2)]],
                      constant uint4 &p [[buffer(4)]],
                      uint i [[thread_position_in_grid]]) {
    if (i >= p.x) {
        return;
    }
    ulong v = t[i];
    ulong num = ulong(p.y);
    ulong den = ulong(p.z);
    ulong q = v / den;
    ulong r = ((v % den) * num) / den;
    t[i] = q > (0xfffffffffffffffful - r) / num ? 0xfffffffffffffffful : q * num + r;
}
";

/// The timestamp scale kernel's entry point in [`QUERY_MSL`]: counter heap ticks to the
/// front's unit, in place (see the module docs); dispatched with [`BINARY_THREADS`] threads per
/// group.
pub(crate) const TICKS_ENTRY: &str = "vmm_ticks";

/// The reduced ratio (num, den) that turns counter heap ticks at `heap_hz` into ticks at
/// `front_hz`, the rate the front reports: None when either rate is 0 or a reduced term does not
/// fit 32 bits (the kernel's products then could overflow; timestamps replay).
pub(crate) fn tick_ratio(heap_hz: u64, front_hz: u64) -> Option<(u32, u32)> {
    if heap_hz == 0 || front_hz == 0 {
        return None;
    }
    let (mut a, mut b) = (heap_hz, front_hz);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    Some((
        u32::try_from(front_hz / a).ok()?,
        u32::try_from(heap_hz / a).ok()?,
    ))
}

/// The unit native timestamps land in: `sampleTimestamps`' ns, the unit of the replay's raw
/// GPU timestamps and of GetClockCalibration's GPU value, whatever rate the front measured and
/// reports (a rate that misses the 1 GHz snap must not move native
/// values away from the replay's). The jobs' scale and the activation bracket both use it.
pub(crate) const STAMP_UNIT_HZ: u64 = 1_000_000_000;

/// The scale of counter heap ticks at `heap_hz` into [`STAMP_UNIT_HZ`] ([`tick_ratio`]).
pub(crate) fn stamp_ratio(heap_hz: u64) -> Option<(u32, u32)> {
    tick_ratio(heap_hz, STAMP_UNIT_HZ)
}

/// Counter heap ticks at `heap_hz` in [`STAMP_UNIT_HZ`], as [`TICKS_ENTRY`] computes them;
/// None without a 32-bit [`stamp_ratio`].
pub(crate) fn ticks_ns(ticks: u64, heap_hz: u64) -> Option<u64> {
    stamp_ratio(heap_hz).map(|(num, den)| scale_ticks(ticks, num, den))
}

/// [`TICKS_ENTRY`]'s arithmetic on the CPU: `floor(t * num / den)` as
/// `(t / den) * num + ((t % den) * num) / den`, whose second product stays below 2^64 for 32-bit
/// terms; a result past u64 saturates.
pub(crate) fn scale_ticks(t: u64, num: u32, den: u32) -> u64 {
    let (num, den) = (u64::from(num), u64::from(den));
    let (q, r) = (t / den, ((t % den) * num) / den);
    if q > (u64::MAX - r) / num {
        u64::MAX
    } else {
        q * num + r
    }
}

/// Compute-table indices of the kernel's buffers.
const BIN_SRC: u32 = 2;
const BIN_DST: u32 = 3;
const BIN_COUNT: u32 = 4;

/// A query heap id (0: none) and its results buffer.
type HeapBuf<B> = (u32, Option<Arc<Obj12<B>>>);

/// Whether a D3D12 query type counts samples (the native path's occlusion kinds).
pub(super) fn occlusion(kind: u32) -> bool {
    kind == query_kind::OCCLUSION || kind == query_kind::BINARY_OCCLUSION
}

/// The occlusion query counting now.
#[derive(Clone, Copy)]
struct Occ {
    heap: u32,
    index: u32,
}

/// A timestamp in the job's counter heap, not resolved into its query heap yet.
struct Stamp {
    slot: u32,
    heap: u32,
    offset: u64,
}

/// A list's query state.
#[derive(Default)]
pub(super) struct Queries {
    active: Option<Occ>,
    /// Per record: the heap of the next occlusion BeginQuery at or after it (0: none); empty
    /// when the list has none.
    next_heap: Vec<u32>,
    /// (heap, index) zeroed at the list start and not begun since.
    zeroed: HashSet<(u32, u32)>,
    stamps: Vec<Stamp>,
    /// The command buffer being recorded has had its counter heap resolve.
    resolved: bool,
}

impl Queries {
    /// The list continues in a new command buffer.
    pub(super) fn buffer_began(&mut self) {
        self.resolved = false;
    }

    /// An occlusion query is counting.
    pub(super) fn counting(&self) -> bool {
        self.active.is_some()
    }
}

impl<E: Enc12, P: DataPages, H: Hooks12> Lst<'_, E, P, H> {
    /// The heap's results buffer, checked to hold queries `first..first + count`.
    fn heap_buf(
        &mut self,
        heap: u32,
        first: u32,
        count: u32,
    ) -> Result<Arc<Obj12<E::B>>, ListFail> {
        let o = self.buffer(heap)?;
        let Obj12::Buffer(b) = &*o else {
            return Err(ListFail::Missing(heap));
        };
        let end = (u64::from(first) + u64::from(count)) * RESULT;
        if end > b.len {
            return Err(ListFail::Malformed("query index past its heap"));
        }
        Ok(o)
    }

    /// Before the first record: the pass-heap table, and one compute encoder that zeroes every
    /// slot whose first query record in the list is its BeginQuery.
    pub(super) fn queries_start(&mut self) -> Result<(), ListFail> {
        let recs = &self.recs;
        if !recs.iter().any(|r| matches!(r, Rec::BeginQuery { .. })) {
            return Ok(());
        }
        let mut next = vec![0; recs.len() + 1];
        for (i, r) in recs.iter().enumerate().rev() {
            next[i] = match r {
                Rec::BeginQuery { heap, .. } => *heap,
                _ => next[i + 1],
            };
        }
        let mut seen = HashSet::new();
        let mut resolved: Vec<(u32, u32, u32)> = Vec::new();
        let mut zero: Vec<(u32, u32)> = Vec::new();
        for r in recs.iter() {
            match *r {
                Rec::BeginQuery { heap, index } => {
                    let read_before = resolved.iter().any(|&(h, first, count)| {
                        h == heap && index >= first && index - first < count
                    });
                    if seen.insert((heap, index)) && !read_before {
                        zero.push((heap, index));
                    }
                }
                Rec::ResolveQuery { heap, first, count } => resolved.push((heap, first, count)),
                _ => {}
            }
        }
        self.q.next_heap = next;
        if zero.is_empty() {
            return Ok(());
        }
        if self.chain.open {
            return Err(ListFail::Fallback(Cause::SuspendQuery));
        }
        zero.sort_unstable();
        let mut i = 0;
        while i < zero.len() {
            let (heap, first) = zero[i];
            let mut n = 1;
            while first
                .checked_add(n as u32)
                .is_some_and(|next| zero.get(i + n) == Some(&(heap, next)))
            {
                n += 1;
            }
            let o = self.heap_buf(heap, first, n as u32)?;
            let Obj12::Buffer(b) = &*o else {
                return Err(ListFail::Missing(heap));
            };
            self.ensure_compute()?;
            self.enc
                .fill_buffer(&b.buf, u64::from(first) * RESULT, n as u64 * RESULT, 0);
            self.stats.fills += 1;
            i += n;
        }
        self.q.zeroed = zero.into_iter().collect();
        self.enc
            .encoder_barrier(Stages::BLIT, Stages::COMPUTE, Visibility::DEVICE);
        self.stats.encoder_barriers += 1;
        Ok(())
    }

    /// The heap a render pass opened now counts into (0: none), and its buffer.
    pub(super) fn pass_heap(&mut self) -> Result<HeapBuf<E::B>, ListFail> {
        let heap = match self.q.active {
            Some(a) => a.heap,
            None => self.q.next_heap.get(self.at).copied().unwrap_or(0),
        };
        if heap == 0 {
            return Ok((0, None));
        }
        Ok((heap, Some(self.buffer(heap)?)))
    }

    /// After a render pass opened: the counting query counts in it.
    pub(super) fn pass_opened(&mut self) {
        if let (Some(a), Open::Render(p)) = (self.q.active, &self.open)
            && p.vis == a.heap
        {
            self.enc
                .set_visibility_mode(VisMode::Counting, u64::from(a.index) * RESULT);
        }
    }

    pub(super) fn begin_query(&mut self, heap: u32, kind: u32, index: u32) -> Result<(), ListFail> {
        if !occlusion(kind) {
            return Err(ListFail::Fallback(Cause::Query));
        }
        if self.q.active.is_some() {
            return Err(ListFail::Fallback(Cause::QueryOverlap));
        }
        if u64::from(index) * RESULT > MAX_VIS_OFFSET {
            return Err(ListFail::Fallback(Cause::QueryOffset));
        }
        let o = self.heap_buf(heap, index, 1)?;
        if !self.q.zeroed.remove(&(heap, index)) {
            self.zero_slot(&o, index)?;
        }
        self.q.active = Some(Occ { heap, index });
        match &self.open {
            Open::Render(p) if p.chained => Err(ListFail::Fallback(Cause::SuspendQuery)),
            Open::Render(p) if p.vis == heap => {
                self.enc
                    .set_visibility_mode(VisMode::Counting, u64::from(index) * RESULT);
                Ok(())
            }
            Open::Render(_) => {
                self.close();
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Zeroes one slot that was read or counted into earlier in the list (a pass split), with
    /// barriers against the copies and fills around it in the same compute encoder.
    fn zero_slot(&mut self, heap: &Arc<Obj12<E::B>>, index: u32) -> Result<(), ListFail> {
        let Obj12::Buffer(b) = &**heap else {
            return Ok(());
        };
        if self.chain.open {
            return Err(ListFail::Fallback(Cause::SuspendQuery));
        }
        let was_open = matches!(self.open, Open::Compute);
        self.ensure_compute()?;
        if was_open {
            self.enc
                .encoder_barrier(Stages::COMPUTE, Stages::BLIT, Visibility::DEVICE);
            self.stats.encoder_barriers += 1;
        }
        self.enc
            .fill_buffer(&b.buf, u64::from(index) * RESULT, RESULT, 0);
        self.stats.fills += 1;
        self.enc
            .encoder_barrier(Stages::BLIT, Stages::COMPUTE, Visibility::DEVICE);
        self.stats.encoder_barriers += 1;
        Ok(())
    }

    pub(super) fn end_query(&mut self, heap: u32, kind: u32, index: u32) -> Result<(), ListFail> {
        if kind == query_kind::TIMESTAMP {
            return self.stamp(heap, index);
        }
        if !occlusion(kind) {
            return Err(ListFail::Fallback(Cause::Query));
        }
        match self.q.active.take() {
            Some(a) if a.heap == heap && a.index == index => {}
            _ => return Err(ListFail::Malformed("EndQuery without its BeginQuery")),
        }
        if let Open::Render(p) = &self.open
            && p.vis == heap
        {
            self.enc.set_visibility_mode(VisMode::Disabled, 0);
        }
        Ok(())
    }

    /// A timestamp query: into the job's counter heap now, into the query heap later. Inside a
    /// pass it goes into the pass's encoder (after its earlier draws). Anywhere else it gets an
    /// empty 1×1 render encoder of its own, opened behind the H1 queue barrier (after all earlier
    /// work, D3D12's rule) and ended at once, so the next encoder's H1 barrier waits for it: a
    /// command-buffer `writeTimestampIntoHeap:` holds no later work back ("work after this call
    /// may or may not have started"), and in the GPU probe 23 of 500 command-buffer stamps were
    /// written ~200 µs late, 6-38 µs after the next pass's own stamp (2026-11-27). A compute
    /// encoder takes none: a compute-encoder timestamp after a copy never resolved (2026-11-26).
    fn stamp(&mut self, heap: u32, index: u32) -> Result<(), ListFail> {
        self.heap_buf(heap, index, 1)?;
        if matches!(self.open, Open::Compute) {
            self.close();
        }
        let slot = if matches!(self.open, Open::Render(_)) {
            self.enc.timestamp()
        } else {
            self.chain.free()?;
            let desc = PassDesc {
                colors: Vec::new(),
                depth: None,
                stencil: None,
                width: 1,
                height: 1,
                samples: 1,
                visibility: None,
                suspending: false,
                resuming: false,
            };
            if !self.enc.open_render(&desc) {
                return Err(ListFail::Metal("timestamp pass"));
            }
            self.open_barrier();
            let slot = self.enc.timestamp();
            self.enc.end_encoder();
            self.stats.stamp_passes += 1;
            self.after_encoder();
            slot
        };
        let Some(slot) = slot else {
            return Err(ListFail::Fallback(Cause::TimestampHeap));
        };
        self.q.stamps.push(Stamp {
            slot,
            heap,
            offset: u64::from(index) * RESULT,
        });
        Ok(())
    }

    /// Resolves the pending timestamps (of `heap` only, if given) into their query heaps, runs
    /// of consecutive entries and offsets in one call each.
    fn flush_stamps(&mut self, heap: Option<u32>) -> Result<(), ListFail> {
        let (todo, keep): (Vec<Stamp>, Vec<Stamp>) = std::mem::take(&mut self.q.stamps)
            .into_iter()
            .partition(|s| heap.is_none_or(|h| h == s.heap));
        self.q.stamps = keep;
        if todo.is_empty() {
            return Ok(());
        }
        if !matches!(self.open, Open::Compute) {
            self.close();
            if self.chain.open {
                return Err(ListFail::Fallback(Cause::SuspendQuery));
            }
        }
        let mut i = 0;
        while i < todo.len() {
            let s = &todo[i];
            let mut n = 1;
            while todo.get(i + n).is_some_and(|t| {
                t.heap == s.heap
                    && t.slot == s.slot + n as u32
                    && t.offset == s.offset + n as u64 * RESULT
            }) {
                n += 1;
            }
            let o = self.buffer(s.heap)?;
            let Obj12::Buffer(b) = &*o else {
                return Err(ListFail::Missing(s.heap));
            };
            if ONE_RESOLVE_PER_BUFFER && self.q.resolved {
                self.close();
                self.next_buffer();
            }
            self.ensure_compute()?;
            self.enc.stamp_fence();
            self.close();
            self.enc
                .resolve_timestamps(s.slot, n as u32, &b.buf, s.offset);
            self.q.resolved = true;
            if let Some((num, den)) = self.enc.stamp_scale() {
                let reg = self.reg;
                let Some(k) = reg.kernels() else {
                    return Err(ListFail::Fallback(Cause::TimestampHeap));
                };
                let p = [n as u32, num, den, 0];
                self.query_kernel(&k.ticks, &[(BIN_SRC, b.addr + s.offset)], &p, n as u32)?;
            }
            i += n;
        }
        Ok(())
    }

    /// ResolveQueryData: a copy of queries `first..first + count` into `dst` at `dst_offset`.
    #[allow(clippy::too_many_arguments, reason = "one argument per Cmd12 field")]
    pub(super) fn resolve_query(
        &mut self,
        heap: u32,
        kind: u32,
        first: u32,
        count: u32,
        dst: u32,
        dst_offset: u64,
    ) -> Result<(), ListFail> {
        if !occlusion(kind) && kind != query_kind::TIMESTAMP {
            return Err(ListFail::Fallback(Cause::Query));
        }
        if self
            .q
            .active
            .is_some_and(|a| a.heap == heap && a.index >= first && a.index - first < count)
        {
            return Err(ListFail::Malformed(
                "ResolveQueryData of a query in progress",
            ));
        }
        let h = self.heap_buf(heap, first, count)?;
        let d = self.buffer(dst)?;
        let (Obj12::Buffer(hb), Obj12::Buffer(db)) = (&*h, &*d) else {
            return Err(ListFail::Missing(dst));
        };
        let len = u64::from(count) * RESULT;
        if !dst_offset.is_multiple_of(RESULT)
            || dst_offset.checked_add(len).is_none_or(|e| e > db.len)
        {
            return Err(ListFail::Malformed("ResolveQueryData past its destination"));
        }
        if count == 0 {
            return Ok(());
        }
        if kind == query_kind::TIMESTAMP {
            self.flush_stamps(Some(heap))?;
        }
        if kind == query_kind::BINARY_OCCLUSION {
            return self.binary_kernel(
                hb.addr + u64::from(first) * RESULT,
                db.addr + dst_offset,
                count,
            );
        }
        self.prepare_copy(dst)?;
        self.enc
            .copy_buffer(&hb.buf, u64::from(first) * RESULT, &db.buf, dst_offset, len);
        self.stats.copies += 1;
        Ok(())
    }

    /// ResolveQueryData of binary queries: [`QUERY_MSL`] over `count` results from Metal
    /// address `src` into `dst`, between its own barriers (never elided: a D3D12 barrier
    /// after a resolve names the copy stage, not the dispatch).
    fn binary_kernel(&mut self, src: u64, dst: u64, count: u32) -> Result<(), ListFail> {
        let reg = self.reg;
        let Some(k) = reg.kernels() else {
            return Err(ListFail::Fallback(Cause::Query));
        };
        self.query_kernel(
            &k.binary,
            &[(BIN_SRC, src), (BIN_DST, dst)],
            &[count],
            count,
        )
    }

    /// One [`QUERY_MSL`] kernel over `count` queries: `buffers` (compute-table index, Metal
    /// address), its parameter words at [`BIN_COUNT`], between its own barriers.
    fn query_kernel(
        &mut self,
        pso: &<E::B as Backend12>::ComputePso,
        buffers: &[(u32, u64)],
        words: &[u32],
        count: u32,
    ) -> Result<(), ListFail> {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let params = self
            .pages
            .pages
            .write(&bytes, 16)
            .ok_or(ListFail::Metal("data pages"))?;
        self.flush_clears()?;
        let was_open = matches!(self.open, Open::Compute);
        self.ensure_compute()?;
        self.emit_pending();
        if was_open {
            self.enc
                .encoder_barrier(Stages::COMPUTE, Stages::DISPATCH, Visibility::DEVICE);
            self.stats.encoder_barriers += 1;
        }
        self.enc.set_compute_pso(pso);
        self.compute_pso_applied = None;
        for &(index, addr) in buffers {
            self.enc.set_address(index, addr);
        }
        self.enc.set_address(BIN_COUNT, params);
        self.enc.dispatch(
            [count.div_ceil(BINARY_THREADS), 1, 1],
            [BINARY_THREADS, 1, 1],
        );
        self.enc
            .encoder_barrier(Stages::DISPATCH, Stages::COMPUTE, Visibility::DEVICE);
        self.stats.encoder_barriers += 1;
        self.copy_dsts.clear();
        Ok(())
    }

    /// At the list end: no query counting, every timestamp resolved.
    pub(super) fn queries_finish(&mut self) -> Result<(), ListFail> {
        if self.q.active.is_some() {
            return Err(ListFail::Malformed("occlusion query open at the list end"));
        }
        self.flush_stamps(None)
    }
}
