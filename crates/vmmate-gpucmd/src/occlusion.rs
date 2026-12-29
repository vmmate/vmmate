//! Occlusion queries counted by the GPU (docs/designs/gpu-occlusion.md):
//! the wire form of `Ext::Occlusion` (protocol [`crate::MINOR_OCCLUSION`]) and the pure state
//! both sides run, so it tests on every host.
//!
//! - [`Occlusion`]: the command (one opcode, a kind byte).
//! - [`Tracker`] (consumer): which visibility-buffer slot each render encoder counts into while
//!   which queries are active, and what to sum into which result cell when the command buffer
//!   is committed.
//! - [`CellAlloc`] (producer): result cells in the producer's cell region, freed cells held back
//!   until the GPU can no longer write them.
//! - [`PollBudget`] (producer): when a GetData poller is spinning long enough to get "visible".
//!
//! Every value the consumer reads from the producer is untrusted: the tracker accepts any order
//! of Begin, End, encoder and flush events and stays within its bounds.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::cmd::BUFFER_MEMORY_ALIGN;
use crate::wire::{DecodeError, Reader, Sink};

/// Bytes of the cell region at most (8 bytes per cell).
pub const MAX_CELL_BYTES: u64 = 1 << 20;
/// Cells a region holds at most.
pub const MAX_CELLS: u32 = (MAX_CELL_BYTES / 8) as u32;
/// Visibility-buffer slots per command buffer (8 bytes each: 64 KiB, under every Apple GPU's
/// visibility buffer offset limit; MoltenVK found M1's to be finite).
pub const SLOTS: u32 = 8192;
/// Queries active at once (D3D11 lets them overlap); more saturate.
pub const ACTIVE: usize = 32;
/// Slots left when the consumer should start a new command buffer at its next encoder boundary.
pub const SLOTS_RESERVE: u32 = 256;
/// What a query that could not be counted reads: a 4K frame at 2x MSAA ("visible").
pub const VISIBLE: u64 = 3840 * 2160 * 2;

/// [`Occlusion::Copy`]'s destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dst {
    /// Bytes from `offset` (a multiple of 8) of buffer `id`.
    Buffer { id: u32, offset: u64 },
    /// Producer memory (a CPU-visible D3D12 readback heap): `len` bytes at `addr`, both
    /// multiples of [`BUFFER_MEMORY_ALIGN`], which the producer keeps until the next Fence
    /// completes (as `Ext::ReadbackMemory`). The cells land at its start.
    Memory { addr: u64, len: u64 },
}

/// `Ext::Occlusion`: occlusion query commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Occlusion {
    /// The stream's result cells: `len` bytes (at most [`MAX_CELL_BYTES`]) of producer memory at
    /// `addr`, both multiples of [`BUFFER_MEMORY_ALIGN`]. Cell `n` is the little-endian u64 at
    /// `addr + 8 n`; the GPU writes a query's count there before the Fence after its End
    /// completes. Once per stream (a second region is refused); the producer keeps the memory
    /// while the stream lives.
    Cells { addr: u64, len: u64 },
    /// Draws from here on count samples into `cell` until its End (`binary`: the result is
    /// clamped to 1, D3D12 BINARY_OCCLUSION and occlusion predicates). Begin of an active cell
    /// restarts it. Inside or outside a pass.
    Begin { cell: u32, binary: bool },
    /// The query of `cell` stops counting; its result is written by the next Fence.
    End { cell: u32 },
    /// `count` cells from `first` into `dst` as little-endian u64 (D3D12 ResolveQueryData), in
    /// stream order after the sums of every query ended before it. Outside passes.
    Copy { first: u32, count: u32, dst: Dst },
}

mod kind {
    pub const CELLS: u8 = 0;
    pub const BEGIN: u8 = 1;
    pub const END: u8 = 2;
    pub const COPY_BUFFER: u8 = 3;
    pub const COPY_MEMORY: u8 = 4;
}

fn region_ok(addr: u64, len: u64) -> bool {
    addr != 0
        && len != 0
        && addr.is_multiple_of(BUFFER_MEMORY_ALIGN)
        && len.is_multiple_of(BUFFER_MEMORY_ALIGN)
        && addr.checked_add(len).is_some()
}

impl Occlusion {
    pub(crate) fn encode<S: Sink>(&self, s: &mut S) {
        match *self {
            Occlusion::Cells { addr, len } => {
                s.u8(kind::CELLS);
                s.u64(addr);
                s.u64(len);
            }
            Occlusion::Begin { cell, binary } => {
                s.u8(kind::BEGIN);
                s.u32(cell);
                s.u8(u8::from(binary));
            }
            Occlusion::End { cell } => {
                s.u8(kind::END);
                s.u32(cell);
            }
            Occlusion::Copy { first, count, dst } => {
                match dst {
                    Dst::Buffer { .. } => s.u8(kind::COPY_BUFFER),
                    Dst::Memory { .. } => s.u8(kind::COPY_MEMORY),
                }
                s.u32(first);
                s.u32(count);
                match dst {
                    Dst::Buffer { id, offset } => {
                        s.u32(id);
                        s.u64(offset);
                    }
                    Dst::Memory { addr, len } => {
                        s.u64(addr);
                        s.u64(len);
                    }
                }
            }
        }
    }

    pub(crate) fn decode(r: &mut Reader<'_>) -> Result<Occlusion, DecodeError> {
        let cell = |r: &mut Reader<'_>| {
            let c = r.u32()?;
            if c >= MAX_CELLS {
                return Err(r.bad("occlusion cell"));
            }
            Ok(c)
        };
        Ok(match r.u8()? {
            kind::CELLS => {
                let (addr, len) = (r.u64()?, r.u64()?);
                if !region_ok(addr, len) || len > MAX_CELL_BYTES {
                    return Err(r.bad("occlusion cell region"));
                }
                Occlusion::Cells { addr, len }
            }
            kind::BEGIN => Occlusion::Begin {
                cell: cell(r)?,
                binary: r.bool("binary")?,
            },
            kind::END => Occlusion::End { cell: cell(r)? },
            k @ (kind::COPY_BUFFER | kind::COPY_MEMORY) => {
                let (first, count) = (r.u32()?, r.u32()?);
                if count == 0 || first.checked_add(count).is_none_or(|e| e > MAX_CELLS) {
                    return Err(r.bad("occlusion copy range"));
                }
                let dst = if k == kind::COPY_BUFFER {
                    let (id, offset) = (r.u32()?, r.u64()?);
                    if !offset.is_multiple_of(8)
                        || offset.checked_add(u64::from(count) * 8).is_none()
                    {
                        return Err(r.bad("occlusion copy offset"));
                    }
                    Dst::Buffer { id, offset }
                } else {
                    let (addr, len) = (r.u64()?, r.u64()?);
                    if !region_ok(addr, len) || len < u64::from(count) * 8 {
                        return Err(r.bad("occlusion copy memory"));
                    }
                    Dst::Memory { addr, len }
                };
                Occlusion::Copy { first, count, dst }
            }
            _ => return Err(r.bad("occlusion kind")),
        })
    }
}

// ---------------------------------------------------------------- consumer: the tracker

/// Metal's visibility result mode for the open encoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Disabled,
    Boolean,
    Counting,
}

/// What the consumer does to the render encoder of a draw, before it: count the draws from here on in `slot`
/// (byte offset `8 * slot` of the command buffer's visibility buffer) with `mode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetMode {
    pub mode: Mode,
    pub slot: u32,
}

/// [`Entry::flags`].
pub mod flags {
    /// The cell starts from 0 (the query's first sum since its Begin), else from its value.
    pub const OVERWRITE: u32 = 1;
    /// Clamp the result to 1.
    pub const BINARY: u32 = 2;
    /// The query could not be counted: the cell reads [`super::VISIBLE`] (1 if binary).
    pub const SATURATED: u32 = 4;
}

/// One query's sum at a flush: `cell` = (OVERWRITE ? 0 : `cell`) + the `count` slots listed from
/// `first` in [`Flush::slots`]. The layout of the sum kernel's input (four u32).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub cell: u32,
    pub first: u32,
    pub count: u32,
    pub flags: u32,
}

/// What a command buffer's sum kernel gets: one entry per query (at most one per cell), and the
/// slot indices the entries name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Flush {
    pub entries: Vec<Entry>,
    pub slots: Vec<u32>,
}

impl Flush {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// The value a flush writes, computed as the sum kernel does (for tests and the CPU fallback).
pub fn apply(e: &Entry, slots: &[u32], visibility: &[u64], old: u64) -> u64 {
    let binary = e.flags & flags::BINARY != 0;
    if e.flags & flags::SATURATED != 0 {
        return if binary { 1 } else { VISIBLE };
    }
    let mut v = if e.flags & flags::OVERWRITE != 0 {
        0
    } else {
        old
    };
    let ids = slots
        .get(e.first as usize..)
        .and_then(|s| s.get(..e.count as usize))
        .unwrap_or_default();
    for &s in ids {
        v = v.wrapping_add(visibility.get(s as usize).copied().unwrap_or(0));
    }
    if binary { v.min(1) } else { v }
}

#[derive(Clone, Debug)]
struct Query {
    cell: u32,
    binary: bool,
    /// An earlier command buffer already wrote a partial sum since Begin.
    flushed: bool,
    saturated: bool,
    /// Slots of this command buffer counting toward it.
    slots: Vec<u32>,
}

/// Counters (executor stats).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub begins: u64,
    pub segments: u64,
    pub sums: u64,
    pub saturated: u64,
    /// End without Begin, Begin past the region.
    pub ignored: u64,
}

/// The consumer's occlusion state for one stream (see the module docs). Pure: the executor
/// turns its answers into Metal calls.
///
/// The executor reports every Begin and End, and every draw it encodes: [`Tracker::draw`] with
/// the render encoder the draw goes to (a number that changes with each encoder) and whether
/// that encoder's pass carries the visibility buffer. Draws it cannot see (a parallel encoder's
/// recording) are [`Tracker::blind`]. Segments open lazily at a draw, so encoders without draws
/// (clears, resolves, reopened passes) use no slot, and an implicit encoder end anywhere in the
/// executor needs no hook: the next draw names a new encoder.
#[derive(Clone, Debug)]
pub struct Tracker {
    cells: u32,
    active: Vec<Query>,
    ended: Vec<Query>,
    ended_at: BTreeMap<u32, usize>,
    /// The encoder of the last draw, and whether its pass carries the visibility buffer.
    encoder: Option<(u64, bool)>,
    /// That encoder counts into a slot (a segment is open).
    counting: bool,
    /// The active set changed since the open segment began.
    dirty: bool,
    next_slot: u32,
    /// A segment was opened since the last flush.
    counted: bool,
    pub stats: Stats,
}

impl Default for Tracker {
    fn default() -> Self {
        Tracker::new(0)
    }
}

impl Tracker {
    /// A tracker for a region of `cells` cells (0: no region yet, every Begin is ignored).
    pub fn new(cells: u32) -> Tracker {
        Tracker {
            cells: cells.min(MAX_CELLS),
            active: Vec::new(),
            ended: Vec::new(),
            ended_at: BTreeMap::new(),
            encoder: None,
            counting: false,
            dirty: false,
            next_slot: 0,
            counted: false,
            stats: Stats::default(),
        }
    }

    /// The region's cell count.
    pub fn cells(&self) -> u32 {
        self.cells
    }

    /// Sets the region's cell count (the first [`Occlusion::Cells`]).
    pub fn set_cells(&mut self, cells: u32) {
        self.cells = cells.min(MAX_CELLS);
    }

    /// Whether any query is active or waits for its sum.
    pub fn busy(&self) -> bool {
        !self.active.is_empty() || !self.ended.is_empty()
    }

    /// Whether an ended query among cells `first..first + count` still waits for its sum
    /// (a copy of those cells must follow the next flush).
    pub fn pending(&self, first: u32, count: u32) -> bool {
        let end = first.saturating_add(count);
        first < end && self.ended_at.range(first..end).next().is_some()
    }

    /// Whether a query is active (passes opened now should carry the visibility buffer).
    pub fn active(&self) -> bool {
        !self.active.is_empty()
    }

    /// The command buffer is running low on slots: the consumer should commit at its next
    /// encoder boundary.
    pub fn wants_flush(&self) -> bool {
        self.next_slot + SLOTS_RESERVE > SLOTS
    }

    /// A segment was opened since the last flush (the consumer's per-encoder flush mode
    /// commits before the next encoder then).
    pub fn counted(&self) -> bool {
        self.counted
    }

    fn mode(&self) -> Mode {
        if self.active.is_empty() {
            Mode::Disabled
        } else if self.active.iter().all(|q| q.binary) {
            Mode::Boolean
        } else {
            Mode::Counting
        }
    }

    fn saturate(&mut self) {
        for q in &mut self.active {
            if !q.saturated {
                q.saturated = true;
                self.stats.saturated += 1;
            }
        }
    }

    fn stop(&mut self) -> Option<SetMode> {
        core::mem::replace(&mut self.counting, false).then_some(SetMode {
            mode: Mode::Disabled,
            slot: 0,
        })
    }

    /// A draw into render encoder `encoder` (`attached`: its pass carries the visibility
    /// buffer): what to tell that encoder before the draw. None: nothing.
    pub fn draw(&mut self, encoder: u64, attached: bool) -> Option<SetMode> {
        if self.encoder.is_none_or(|e| e.0 != encoder) {
            // a new encoder starts with counting disabled (Metal's default)
            self.encoder = Some((encoder, attached));
            self.counting = false;
            self.dirty = true;
        }
        if !self.dirty {
            return None;
        }
        self.dirty = false;
        if self.active.is_empty() {
            return self.stop();
        }
        let attached = self.encoder.is_some_and(|e| e.1);
        if !attached || self.next_slot >= SLOTS {
            // these draws cannot be counted: what is active reads "visible"
            self.saturate();
            return self.stop();
        }
        let slot = self.next_slot;
        self.next_slot += 1;
        self.stats.segments += 1;
        self.counted = true;
        for q in &mut self.active {
            q.slots.push(slot);
        }
        self.counting = true;
        Some(SetMode {
            mode: self.mode(),
            slot,
        })
    }

    /// Draws the tracker cannot see (encoded elsewhere): every active query reads "visible".
    pub fn blind(&mut self) {
        self.saturate();
    }

    fn take_active(&mut self, cell: u32) -> Option<Query> {
        let i = self.active.iter().position(|q| q.cell == cell)?;
        Some(self.active.swap_remove(i))
    }

    fn push_ended(&mut self, q: Query) {
        match self.ended_at.get(&q.cell) {
            // (a later instance of the cell supersedes an unflushed one: D3D's re-Begin)
            Some(&i) => self.ended[i] = q,
            None => {
                self.ended_at.insert(q.cell, self.ended.len());
                self.ended.push(q);
            }
        }
    }

    /// Begin of `cell`.
    pub fn begin(&mut self, cell: u32, binary: bool) {
        if cell >= self.cells {
            self.stats.ignored += 1;
            return;
        }
        self.stats.begins += 1;
        self.dirty = true;
        // a restart discards the running instance; an ended, unflushed one of the cell is
        // superseded by this one (its sum would only be overwritten)
        let _ = self.take_active(cell);
        if let Some(i) = self.ended_at.remove(&cell) {
            self.ended.swap_remove(i);
            if let Some(moved) = self.ended.get(i) {
                self.ended_at.insert(moved.cell, i);
            }
        }
        let q = Query {
            cell,
            binary,
            flushed: false,
            saturated: false,
            slots: Vec::new(),
        };
        if self.active.len() >= ACTIVE {
            // too many at once: "visible", written at the next flush
            self.stats.saturated += 1;
            self.push_ended(Query {
                saturated: true,
                ..q
            });
            return;
        }
        self.active.push(q);
    }

    /// End of `cell` (ignored when it is not active).
    pub fn end(&mut self, cell: u32) {
        let Some(q) = self.take_active(cell) else {
            if !self.ended_at.contains_key(&cell) {
                self.stats.ignored += 1;
            }
            return;
        };
        self.dirty = true;
        self.push_ended(q);
    }

    /// The command buffer is being committed (its encoders ended): the sums to encode before
    /// it is. Active queries carry over to the next command buffer (their partial sums are
    /// written now and added to later); slots start again from 0.
    pub fn flush(&mut self) -> Flush {
        self.encoder = None;
        self.counting = false;
        self.counted = false;
        let mut out = Flush::default();
        let add = |q: &Query, out: &mut Flush| {
            let mut f = 0;
            if !q.flushed {
                f |= flags::OVERWRITE;
            }
            if q.binary {
                f |= flags::BINARY;
            }
            if q.saturated {
                f |= flags::SATURATED;
            }
            let first = out.slots.len() as u32;
            let count = if q.saturated {
                0
            } else {
                out.slots.extend_from_slice(&q.slots);
                q.slots.len() as u32
            };
            out.entries.push(Entry {
                cell: q.cell,
                first,
                count,
                flags: f,
            });
        };
        for q in &self.ended {
            add(q, &mut out);
        }
        for q in &mut self.active {
            if q.slots.is_empty() && !q.saturated {
                continue;
            }
            add(q, &mut out);
            q.flushed = true;
            q.slots.clear();
        }
        self.ended.clear();
        self.ended_at.clear();
        self.next_slot = 0;
        self.stats.sums += out.entries.len() as u64;
        out
    }
}

// ---------------------------------------------------------------- producer: cells

/// Result cells of a region of `n` cells: first-fit runs, freed runs held until the fence they
/// were freed at completes (a sum the GPU still owes never lands in a reused cell).
#[derive(Clone, Debug, Default)]
pub struct CellAlloc {
    /// Free runs (first, count), sorted by first, coalesced.
    free: Vec<(u32, u32)>,
    held: Vec<(u64, u32, u32)>,
}

impl CellAlloc {
    pub fn new(n: u32) -> CellAlloc {
        let n = n.min(MAX_CELLS);
        CellAlloc {
            free: if n > 0 {
                alloc::vec![(0, n)]
            } else {
                Vec::new()
            },
            held: Vec::new(),
        }
    }

    /// `count` consecutive cells, or None when no run is that long (after taking back what
    /// `completed` allows).
    pub fn alloc(&mut self, count: u32, completed: u64) -> Option<u32> {
        if count == 0 {
            return None;
        }
        self.reclaim(completed);
        let i = self.free.iter().position(|&(_, n)| n >= count)?;
        let (first, n) = self.free[i];
        if n == count {
            self.free.remove(i);
        } else {
            self.free[i] = (first + count, n - count);
        }
        Some(first)
    }

    /// Gives back `count` cells from `first` once fence `fence` completed.
    pub fn free(&mut self, first: u32, count: u32, fence: u64) {
        if count > 0 {
            self.held.push((fence, first, count));
        }
    }

    fn reclaim(&mut self, completed: u64) {
        let mut i = 0;
        while i < self.held.len() {
            if self.held[i].0 <= completed {
                let (_, first, count) = self.held.swap_remove(i);
                self.give_back(first, count);
            } else {
                i += 1;
            }
        }
    }

    fn give_back(&mut self, first: u32, count: u32) {
        let i = self.free.partition_point(|&(f, _)| f < first);
        self.free.insert(i, (first, count));
        // coalesce with the neighbours
        if i + 1 < self.free.len() && self.free[i].0 + self.free[i].1 == self.free[i + 1].0 {
            self.free[i].1 += self.free[i + 1].1;
            self.free.remove(i + 1);
        }
        if i > 0 && self.free[i - 1].0 + self.free[i - 1].1 == self.free[i].0 {
            self.free[i - 1].1 += self.free[i].1;
            self.free.remove(i);
        }
    }

    /// Free cells (not counting held ones).
    pub fn available(&self) -> u64 {
        self.free.iter().map(|&(_, n)| u64::from(n)).sum()
    }
}

// ---------------------------------------------------------------- producer: poll budget

/// Not-ready polls closer together than this count as spinning.
pub const SPIN_GAP_NS: u64 = 1_000_000;
/// Spinning on one issued query for this long answers "visible".
pub const POLL_BUDGET_NS: u64 = 2_000_000;

/// One issued query's not-ready polls (reset at each End).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PollBudget {
    last: u64,
    spun: u64,
}

impl PollBudget {
    /// A not-ready poll at `now` (ns, monotonic): true once the poller has spun past the budget
    /// (the query then answers "visible"). Polls further apart than [`SPIN_GAP_NS`] (once a
    /// frame) never use the budget up.
    pub fn not_ready(&mut self, now: u64) -> bool {
        if self.last != 0 {
            let gap = now.saturating_sub(self.last);
            if gap < SPIN_GAP_NS {
                self.spun = self.spun.saturating_add(gap);
            }
        }
        self.last = now.max(1);
        self.spun >= POLL_BUDGET_NS
    }

    /// Whether the budget is used up.
    pub fn spent(&self) -> bool {
        self.spun >= POLL_BUDGET_NS
    }
}
