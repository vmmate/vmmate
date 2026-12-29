//! Chunk mode (docs/designs/d3d12-parallel.md): a [`Recorder`] that records one D3D12 command list
//! on a replay worker into a buffer of its own, which the device recorder later splices into its
//! ring in submission order ([`Recorder::splice`]).
//!
//! A chunk recorder tracks state and forms passes exactly like the device's, against the same
//! consumer version and GPU hello, with these differences:
//! - its records go to a `Vec<u8>` ([`Sink`]); nothing is committed or kicked;
//! - it accepts only the opcodes a list's replay legitimately sends ([`allowed`]); anything else,
//!   any fence wait and any upload-heap allocation *spoils* the chunk, and the caller replays the
//!   list on the device recorder instead;
//! - uploads are staged inline (the splice moves those over [`INLINE_MAX`] to the device heap);
//! - object ids come from the device's counter ([`Recorder::share_ids`]);
//! - inline constant buffers are copied from the device recorder on first touch, unwritten
//!   (version 0); sending an unwritten one, or a partial update of one, spoils the chunk (its
//!   contents could be stale: an earlier list not spliced yet may write it). The splice hands the
//!   written ones back;
//! - it starts with its compute state unknown, so its first dispatch sends the whole compute
//!   binding (the consumer keeps compute state across passes and chunks).

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::*;

/// What a chunk recorder needs from the device recorder (taken once per worker).
#[derive(Clone)]
pub struct Cfg {
    main: Arc<Mutex<Recorder>>,
    ids: Arc<AtomicU32>,
    minor: u16,
    hello: Option<vmmate_gpucmd::GpuHello>,
    inline_on: bool,
    full_sync: bool,
    a8_r8: bool,
    occl_on: bool,
    occl_minor: u16,
    budget: Arc<Budget>,
    buffer_memory: bool,
    /// D3D11 deferred contexts (docs/designs/d3d11-deferred-par.md): an inline constant buffer
    /// the chunk did not write is patched at the splice instead of spoiling the chunk.
    d3d11: bool,
}

impl Cfg {
    /// The same configuration for D3D11 deferred contexts' chunks (see the field).
    pub fn for_d3d11(&self) -> Cfg {
        Cfg {
            d3d11: true,
            ..self.clone()
        }
    }
    /// The same configuration with a budget of its own of `max` bytes (tests).
    pub fn with_budget(&self, max: usize) -> Cfg {
        Cfg {
            budget: Arc::new(Budget::new(max)),
            ..self.clone()
        }
    }
    /// Bytes the chunks of this configuration hold now (recorded, not yet dropped).
    pub fn budget_used(&self) -> usize {
        self.budget.used.load(Ordering::Relaxed)
    }
    /// Whether the device's consumer reads buffers in place (`BufferMemory`, protocol 1.4):
    /// without it every chunk re-uploads the upload-heap ranges it reads.
    pub fn buffer_memory(&self) -> bool {
        self.buffer_memory
    }
}

/// A chunk recorder's ring and upload heap, kept by a worker between lists
/// ([`Recorder::into_chunk_maps`], [`Recorder::new_chunk`]).
pub struct ChunkMaps {
    ring: Mapping,
    heap: Mapping,
}

impl ChunkMaps {
    /// The ring's address (tests: the next chunk reuses it).
    #[cfg(test)]
    pub fn ring_addr(&self) -> usize {
        self.ring.as_ptr() as usize
    }
}

/// The record bytes (buffer capacity) every chunk of one Execute holds until it is spliced or
/// dropped: workers may run ahead of the splice, so this bounds the Execute's memory.
pub(super) struct Budget {
    used: AtomicUsize,
    max: usize,
}

impl Budget {
    fn new(max: usize) -> Budget {
        Budget {
            used: AtomicUsize::new(0),
            max,
        }
    }
    /// Takes `n` bytes; false (nothing taken) past the maximum.
    fn take(&self, n: usize) -> bool {
        let before = self.used.fetch_add(n, Ordering::Relaxed);
        if before + n > self.max {
            self.used.fetch_sub(n, Ordering::Relaxed);
            return false;
        }
        true
    }
    fn give(&self, n: usize) {
        self.used.fetch_sub(n, Ordering::Relaxed);
    }
}

/// Bytes of records all chunks of one Execute hold at most ([`Budget`]); a chunk past it spoils.
const EXECUTE_MAX: usize = 256 << 20;

/// The budget is taken in steps of at least this many bytes (one atomic add per step).
const BUDGET_STEP: usize = 1 << 20;

/// The records of a chunk recorder (see the module docs).
pub(super) struct Sink {
    buf: Vec<u8>,
    spoiled: Option<&'static str>,
    budget: Arc<Budget>,
    /// Bytes of `budget` this sink holds (at least the buffer's capacity).
    charged: usize,
    /// D3D11 mode ([`Cfg::for_d3d11`]).
    d3d11: bool,
    /// D3D11 mode: `SetConstantBytes` records of inline buffers this chunk did not write,
    /// resolved at the splice.
    patches: Vec<Patch>,
    /// D3D11 mode: inline buffers whose last write is the device's, at a marker
    /// ([`Recorder::chunk_external_write`]).
    external: crate::fasthash::FastSet<u32>,
}

/// A `SetConstantBytes` record whose bytes are the device recorder's at the splice: the
/// record at byte `at` of the chunk binds bytes `offset` (size `size`, 0: to the end) of
/// inline buffer `id`.
#[derive(Clone, Copy, Debug)]
pub(super) struct Patch {
    at: usize,
    id: u32,
    offset: u32,
    size: u32,
}

impl Drop for Sink {
    fn drop(&mut self) {
        self.budget.give(std::mem::take(&mut self.charged));
    }
}

impl Sink {
    pub(super) fn push<C: Command + ?Sized>(&mut self, cmd: &C) {
        if self.spoiled.is_some() {
            return;
        }
        let op = cmd.opcode();
        if !allowed(op) {
            self.spoil(spoil_cause(op));
            return;
        }
        let len = RECORD_HEADER + cmd.payload_len();
        let Ok(len32) = u32::try_from(len) else {
            self.spoil("record too large");
            return;
        };
        if self.buf.len() + len > CHUNK_MAX {
            self.spoil("a list over CHUNK_MAX bytes of records");
            return;
        }
        // grow by a quarter (64 KiB to 4 MiB) rather than doubling: the budget counts capacity
        let need = self.buf.len() + len;
        if need > self.buf.capacity() {
            let room = (need / 4).clamp(64 << 10, 4 << 20);
            self.buf.reserve_exact(need + room - self.buf.len());
        }
        let cap = self.buf.capacity();
        if cap > self.charged {
            let n = (cap - self.charged).max(BUDGET_STEP);
            if !self.budget.take(n) {
                self.spoil("the Execute's chunks over EXECUTE_MAX bytes of records");
                return;
            }
            self.charged += n;
        }
        self.buf.extend_from_slice(&len32.to_le_bytes());
        self.buf.extend_from_slice(&op.to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes());
        cmd.encode_payload(&mut self.buf);
    }
    /// Whether inline buffer `id`'s last write in this chunk was the device's (a marker).
    pub(super) fn is_external(&self, id: u32) -> bool {
        !self.external.is_empty() && self.external.contains(&id)
    }
    /// A whole write of inline buffer `id` by the chunk: its contents are the chunk's again.
    pub(super) fn own(&mut self, id: u32) {
        if !self.external.is_empty() {
            self.external.remove(&id);
        }
    }
    /// The next record sends inline buffer `id`'s bytes the chunk does not know (unwritten, or
    /// external): patched at the splice in D3D11 mode, else the chunk spoils (`why`).
    pub(super) fn foreign_inline(&mut self, id: u32, offset: u32, size: u32, why: &'static str) {
        if !self.d3d11 {
            self.spoil(why);
            return;
        }
        if self.spoiled.is_none() {
            self.patches.push(Patch {
                at: self.buf.len(),
                id,
                offset,
                size,
            });
        }
    }
    pub(super) fn spoil(&mut self, why: &'static str) {
        self.spoiled.get_or_insert(why);
        // a spoiled chunk is discarded: its records go now
        spare_give(std::mem::take(&mut self.buf));
        self.budget.give(std::mem::take(&mut self.charged));
    }
}

/// Record buffers of spliced or spoiled chunks, for the next chunks (any worker): a list's
/// records then land in memory that already has the room, instead of growing a new buffer
/// from 64 KiB in steps and copying it each time. At most [`SPARE_BUFS`] buffers of at most
/// [`SPARE_CAP`] bytes each are kept (a buffer's capacity is charged to the Execute budget
/// again by the chunk that takes it).
static SPARE: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
const SPARE_BUFS: usize = 8;
const SPARE_CAP: usize = 1 << 20;

fn spare_take() -> Vec<u8> {
    SPARE
        .lock()
        .ok()
        .and_then(|mut s| s.pop())
        .unwrap_or_default()
}

fn spare_give(mut buf: Vec<u8>) {
    if buf.capacity() == 0 || buf.capacity() > SPARE_CAP {
        return;
    }
    buf.clear();
    if let Ok(mut s) = SPARE.lock()
        && s.len() < SPARE_BUFS
    {
        s.push(buf);
    }
}

/// The per-chunk bookkeeping of a chunk recorder.
pub(super) struct Mode {
    main: Arc<Mutex<Recorder>>,
    /// Ids looked up in the device recorder: Some(size) inline there when first touched, None not
    /// inline.
    looked: crate::fasthash::FastMap<u32, Option<usize>>,
    /// Inline ids this chunk materialised (they stop being inline on the device too).
    materialized: Vec<u32>,
    /// References the chunk's context let go of (`com`'s bind): released after the splice, so
    /// a last release cannot destroy an object before the chunk that uses it is in the ring.
    deferred: Vec<usize>,
}

/// A finished chunk: its records and what the device recorder takes over at the splice.
pub struct ChunkOut {
    buf: Vec<u8>,
    /// D3D11 mode: records patched at the splice, in record order.
    patches: Vec<Patch>,
    /// The Execute budget `buf` holds, given back when the chunk is dropped.
    _held: Held,
    /// Inline constant buffers this chunk wrote: (id, contents).
    inline: Vec<(u32, Vec<u8>)>,
    materialized: Vec<u32>,
    commands: u64,
    uav_writes: u64,
    skipped_draws: u64,
    inline_updates: u64,
    inline_sends: u64,
    update_bytes: u64,
    a8_refused_draws: u64,
}

impl Drop for ChunkOut {
    fn drop(&mut self) {
        spare_give(std::mem::take(&mut self.buf));
    }
}

impl ChunkOut {
    /// Bytes of encoded records.
    pub fn bytes(&self) -> usize {
        self.buf.len()
    }
    /// Commands recorded.
    pub fn commands(&self) -> u64 {
        self.commands
    }
    /// Records patched at each splice (D3D11 mode).
    pub fn patches(&self) -> usize {
        self.patches.len()
    }
}

/// Budget bytes a finished chunk holds until it is dropped.
struct Held {
    budget: Arc<Budget>,
    bytes: usize,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.budget.give(self.bytes);
    }
}

/// Bytes of records a chunk holds at most (the list's uploads are inline in it): a bigger list
/// replays on the device recorder, whose uploads go through the heap as they come.
const CHUNK_MAX: usize = 64 << 20;

/// Bytes of a record header (length, opcode, flags), as in the ring.
const RECORD_HEADER: usize = 8;

/// The opcodes a chunk records: what replaying a D3D12 list's allowed commands sends (passes,
/// state and bindings, draws and dispatches, clears, uploads, GPU copies and resolves, discards,
/// hints). Creation, destruction, fences, presents, readbacks, producer memory, stream output,
/// queries, descriptor-heap and tile writes go to the device recorder only.
pub fn allowed(op: u16) -> bool {
    use vmmate_gpucmd::cmd::op;
    matches!(
        op,
        op::UPDATE_SUBRESOURCE
            | op::BEGIN_PASS
            | op::END_PASS
            | op::SET_STATE
            | op::SET_DYNAMIC
            | op::SET_VERTEX_BUFFERS
            | op::SET_INDEX_BUFFER
            | op::SET_CONSTANT_BUFFER
            | op::SET_CONSTANT_BYTES
            | op::SET_SHADER_RESOURCES
            | op::SET_SAMPLERS
            | op::SET_VIEWPORTS
            | op::SET_SCISSORS
            | op::CLEAR_RTV
            | op::CLEAR_DSV
            | op::DRAW
            | op::DRAW_INDEXED
            | op::COPY_RESOURCE
            | op::COPY_SUBRESOURCE_REGION
            | op::RESOLVE_SUBRESOURCE
            | op::SET_COMPUTE_SHADER
            | op::SET_UAVS
            | op::DISPATCH
            | op::DISPATCH_INDIRECT
            | op::DISPATCH_MESH
            | op::CLEAR_UAV
            | op::SET_GEOMETRY_SHADER
            | op::SET_TESS_SHADERS
            | op::DRAW_INDIRECT
            | op::DRAW_INDEXED_INDIRECT
            | op::UAV_COUNTER
            | op::DISCARD
            | op::COPY_BUFFER_TO_TEXTURE
            | op::RESOLVE_HINT
            | op::DEPTH_BOUNDS
            | op::VERTEX_BUFFER_SIZES
            | op::HEAP_TABLES
            | op::PREWARM_PIPELINE
            | op::PREWARM_COMPUTE
    )
}

fn spoil_cause(op: u16) -> &'static str {
    use vmmate_gpucmd::cmd::op;
    match op {
        op::FENCE => "a fence",
        op::PRESENT | op::PRESENT_REGION => "a present",
        op::READBACK | op::READBACK_MEMORY | op::READ_SO_STATISTICS => "a readback",
        op::DESTROY => "an object destroyed",
        op::BUFFER_MEMORY => "producer memory",
        op::HEAP_WRITE | op::DESCRIPTOR_HEAP => "a descriptor heap write",
        op::TIMESTAMP | op::OCCLUSION | op::SO_QUERY | op::RESOLVE_SO_QUERIES => "a query",
        _ => "an object created or another device-only command",
    }
}

/// How a D3D11 chunk took a deferred list's write of a buffer ([`Recorder::chunk_write11`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Write11 {
    /// An inline buffer, written by the chunk.
    Own,
    /// An inline buffer whose contents are the device's: written by it at the splice.
    Device,
    /// Not an inline buffer (or no D3D11 chunk): nothing done.
    NotInline,
}

/// A record pushed again as it was encoded.
struct Raw<'a> {
    op: u16,
    payload: &'a [u8],
}

impl Command for Raw<'_> {
    fn opcode(&self) -> u16 {
        self.op
    }
    fn encode_payload<S: vmmate_gpucmd::wire::Sink>(&self, s: &mut S) {
        s.put(self.payload);
    }
    fn payload_len(&self) -> usize {
        self.payload.len()
    }
}

/// The records of `buf` from byte `at` to byte `end`: (offset, opcode, whole record). Stops
/// at the first malformed one (none: the buffer is ours).
fn records(buf: &[u8], mut at: usize, end: usize) -> impl Iterator<Item = (usize, u16, &[u8])> {
    let buf = buf.get(..end).unwrap_or(buf);
    std::iter::from_fn(move || {
        let hdr = buf.get(at..at.checked_add(RECORD_HEADER)?)?;
        let len = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        let op = u16::from_le_bytes([hdr[4], hdr[5]]);
        if len < RECORD_HEADER {
            return None;
        }
        let rec = buf.get(at..at.checked_add(len)?)?;
        let here = at;
        at += len;
        Some((here, op, rec))
    })
}

impl Recorder {
    /// The device recorder's object id counter, shared with its chunk recorders from now on.
    pub fn share_ids(&mut self) -> Arc<AtomicU32> {
        self.ids
            .get_or_insert_with(|| Arc::new(AtomicU32::new(self.next_id)))
            .clone()
    }

    /// What a chunk recorder of the device recorder `main` needs (shares its ids from now on).
    pub fn chunk_cfg(main: &Arc<Mutex<Recorder>>) -> Option<Cfg> {
        let mut r = main.lock().ok()?;
        Some(Cfg {
            main: main.clone(),
            ids: r.share_ids(),
            minor: r.tx.prod.consumer_minor(),
            hello: r.tx.prod.gpu_hello(),
            inline_on: r.inline_on,
            full_sync: r.full_sync,
            a8_r8: r.a8_r8,
            occl_on: r.occl_on,
            occl_minor: r.occl_minor,
            budget: Arc::new(Budget::new(EXECUTE_MAX)),
            buffer_memory: r.supports_buffer_memory(),
            d3d11: false,
        })
    }

    /// [`Self::chunk_cfg`] for D3D11 deferred contexts ([`Cfg::for_d3d11`]): every chunk of the
    /// device shares one budget ([`EXECUTE_MAX`] bytes of records not yet dropped), whichever
    /// context recorded it.
    pub fn chunk_cfg11(main: &Arc<Mutex<Recorder>>) -> Option<Cfg> {
        let cfg = Self::chunk_cfg(main)?;
        let budget = main
            .lock()
            .ok()?
            .budget11
            .get_or_insert_with(|| Arc::new(Budget::new(EXECUTE_MAX)))
            .clone();
        Some(Cfg {
            budget,
            d3d11: true,
            ..cfg
        })
    }

    /// A chunk recorder (see the module docs): one per list replayed on a worker, over the
    /// mappings an earlier chunk of this worker left (`maps`) or new ones.
    pub fn new_chunk(cfg: &Cfg, maps: Option<ChunkMaps>) -> Option<Recorder> {
        let (ring, heap) = match maps {
            Some(m) => (m.ring, m.heap),
            None => (
                Mapping::host(ring::ring_bytes(ring::MIN_CAPACITY))?,
                Mapping::host(2 * HEAP_ALIGN as usize)?,
            ),
        };
        let (base, len) = (ring.as_ptr(), ring.len());
        let mut r = Recorder::new(ring, heap).ok()?;
        // the consumer side only answers the version questions, as the device's consumer does
        // SAFETY: the ring was initialised by `Recorder::new` and outlives this consumer, which
        // is the ring's only one and is dropped here.
        let c = unsafe { Consumer::attach(base, len) }.ok()?;
        c.advertise_minor(cfg.minor);
        if let Some(h) = &cfg.hello {
            c.publish_hello(h);
        }
        drop(c);
        r.tx.chunk = Some(Sink {
            buf: spare_take(),
            spoiled: None,
            budget: cfg.budget.clone(),
            charged: 0,
            d3d11: cfg.d3d11,
            patches: Vec::new(),
            external: Default::default(),
        });
        r.chunk = Some(Box::new(Mode {
            main: cfg.main.clone(),
            looked: Default::default(),
            materialized: Vec::new(),
            deferred: Vec::new(),
        }));
        r.ids = Some(cfg.ids.clone());
        r.inline_on = cfg.inline_on;
        r.full_sync = cfg.full_sync;
        r.a8_r8 = cfg.a8_r8;
        r.occl_on = cfg.occl_on;
        r.occl_minor = cfg.occl_minor;
        // the consumer's compute state is whatever the stream before this chunk left
        r.sent_cs = Compute::UNKNOWN;
        Some(r)
    }

    /// A chunk recorder's mappings, for the worker's next chunk (None: not a chunk recorder).
    /// `Recorder::new` initialises the ring again; the heap is never allocated from in chunk
    /// mode (an allocation spoils the chunk), so its old bytes do not matter.
    pub fn into_chunk_maps(self) -> Option<ChunkMaps> {
        self.chunk.as_ref()?;
        let Recorder {
            tx, ring, heap_mem, ..
        } = self;
        // the producer and the kick hook point into the ring: gone before it moves
        drop(tx);
        Some(ChunkMaps {
            ring,
            heap: heap_mem,
        })
    }

    /// Whether D3D12 stream-output targets are bound on the consumer.
    pub fn so12_bound(&self) -> bool {
        self.so12_bound
    }

    /// Whether this is a chunk recorder.
    pub fn is_chunk(&self) -> bool {
        self.chunk.is_some()
    }

    /// Ends a chunk: its open pass ends and pending clears go out. Err: it was spoiled (why).
    pub fn finish_chunk(&mut self) -> Result<ChunkOut, &'static str> {
        self.end_pass();
        self.flush_clears();
        let Some(sink) = self.tx.chunk.as_mut() else {
            return Err("not a chunk recorder");
        };
        if let Some(why) = sink.spoiled {
            return Err(why);
        }
        let buf = std::mem::take(&mut sink.buf);
        let patches = std::mem::take(&mut sink.patches);
        let external = std::mem::take(&mut sink.external);
        let held = Held {
            budget: sink.budget.clone(),
            bytes: std::mem::take(&mut sink.charged),
        };
        let mode = self.chunk.as_mut();
        let materialized = mode
            .map(|m| std::mem::take(&mut m.materialized))
            .unwrap_or_default();
        // (a buffer whose last write was the device's, at a marker, stays the device's)
        let inline = self
            .inline_cbs
            .iter()
            .filter(|(id, c)| c.version > 0 && !external.contains(id))
            .map(|(&id, c)| (id, c.bytes.clone()))
            .collect();
        Ok(ChunkOut {
            buf,
            patches,
            _held: held,
            inline,
            materialized,
            commands: self.tx.commands,
            uav_writes: self.uav_writes,
            skipped_draws: self.skipped_draws,
            inline_updates: self.inline_updates,
            inline_sends: self.inline_sends,
            update_bytes: self.update_bytes,
            a8_refused_draws: self.a8_refused_draws,
        })
    }

    /// Marks this chunk recorder spoiled (no-op on the device recorder).
    pub(super) fn chunk_spoil(&mut self, why: &'static str) {
        if let Some(s) = self.tx.chunk.as_mut() {
            s.spoil(why);
        }
    }

    /// Chunk mode: makes the device recorder's inline constant buffer `id` (if it is one) known
    /// here, unwritten. No-op on the device recorder and for ids already looked up.
    pub(super) fn chunk_pull_inline(&mut self, id: u32) {
        let Some(mode) = self.chunk.as_mut() else {
            return;
        };
        if id == 0 || mode.looked.contains_key(&id) {
            return;
        }
        let entry = mode.main.lock().ok().and_then(|mut m| {
            if m.is_dyncb(id) {
                m.materialize(id);
            }
            m.inline_cbs.get(&id).map(|c| c.bytes.clone())
        });
        mode.looked.insert(id, entry.as_ref().map(Vec::len));
        if let Some(bytes) = entry {
            self.inline_cbs.insert(id, InlineCb { bytes, version: 0 });
        }
    }

    /// Chunk mode: keeps the references `ptrs` (released by the caller of [`Self::take_deferred`]
    /// after the splice). False on the device recorder: the caller releases them now.
    pub fn chunk_defer(&mut self, ptrs: impl IntoIterator<Item = usize>) -> bool {
        let Some(m) = self.chunk.as_mut() else {
            return false;
        };
        m.deferred.extend(ptrs);
        true
    }

    /// The references [`Self::chunk_defer`] kept.
    pub fn take_deferred(&mut self) -> Vec<usize> {
        self.chunk
            .as_mut()
            .map(|m| std::mem::take(&mut m.deferred))
            .unwrap_or_default()
    }

    /// Chunk mode: an inline buffer this chunk materialised (it stops being inline on the device
    /// at the splice too).
    pub(super) fn chunk_materialized(&mut self, id: u32) {
        if let Some(m) = self.chunk.as_mut() {
            m.materialized.push(id);
        }
    }

    /// Splices a finished chunk into this (device) recorder's stream: the open pass ends and
    /// pending clears go out first, then the chunk's records follow as they were encoded, except
    /// uploads with inline data over [`INLINE_MAX`], which are staged into the upload heap (with
    /// its usual waits). The chunk's inline constant buffers and counters are taken over, and the
    /// compute state the consumer has is unknown from here on. Returns the bytes staged into
    /// the upload heap (the second copy of those uploads).
    pub fn splice(&mut self, out: &ChunkOut) -> usize {
        self.splice_begin();
        let staged = self.splice_span(out, 0, out.buf.len());
        self.splice_end(out);
        staged
    }

    /// The first step of a splice in spans ([`Self::splice`]): the open pass ends, pending clears
    /// go out, D3D12 stream-output targets are unbound.
    pub fn splice_begin(&mut self) {
        self.splice_resume();
        if self.so12_bound {
            self.so_targets12([(0, 0, 0, 0, 0); 4]);
        }
    }

    /// Before a span that follows work recorded here outside the splice (a D3D11 list's Op
    /// step): what it left pending (a ClearView's clear, its pass) goes out first, and
    /// persistent-pass mode is left cleanly so the chunk runs self-contained.
    pub fn splice_resume(&mut self) {
        self.end_pass();
        self.flush_clears();
        self.exit_persist_mode();
        self.materialize_all_dyncb();
    }

    /// The records of `out` from byte `from` to byte `to` (offsets from
    /// [`Recorder::chunk_mark`] or [`Recorder::chunk_cut`], or the chunk's ends), as they were encoded,
    /// except uploads with inline data over [`INLINE_MAX`] (staged into the upload heap) and
    /// patched records (D3D11 mode: the bytes of this recorder's inline constant buffer now, or
    /// the buffer itself when it is no longer inline). Returns the bytes staged.
    pub fn splice_span(&mut self, out: &ChunkOut, from: usize, to: usize) -> usize {
        let mut staged = 0;
        let mut tmp = std::mem::take(&mut self.scratch);
        let mut patch = out.patches.partition_point(|p| p.at < from);
        for (at, op, rec) in records(&out.buf, from, to) {
            if let Some(p) = out.patches.get(patch)
                && p.at == at
            {
                patch += 1;
                if let Ok(Cmd::SetConstantBytes { stage, slot, .. }) =
                    vmmate_gpucmd::decode_record(rec)
                {
                    let (tx, cbs) = (&mut self.tx, &self.inline_cbs);
                    match cbs.get(&p.id) {
                        Some(c) => {
                            let len = c.bytes.len();
                            let lo = (p.offset as usize).min(len);
                            let hi = match p.size {
                                0 => len,
                                n => (lo + n as usize).min(len),
                            };
                            let zeros = [0u8; 16];
                            tx.push(&Cmd::SetConstantBytes {
                                stage,
                                slot,
                                bytes: if lo < hi {
                                    &c.bytes[lo..hi]
                                } else {
                                    &zeros[..]
                                },
                            });
                        }
                        None => tx.push(&Cmd::SetConstantBuffer {
                            stage,
                            slot,
                            buffer: p.id,
                            offset: p.offset,
                            size: p.size,
                        }),
                    }
                    self.inline_sends += 1;
                    continue;
                }
            }
            if op == vmmate_gpucmd::cmd::op::UPDATE_SUBRESOURCE
                && let Ok(Cmd::UpdateSubresource {
                    id,
                    subresource,
                    dst_box,
                    row_pitch,
                    depth_pitch,
                    data: Data::Inline(bytes),
                }) = vmmate_gpucmd::decode_record(rec)
                && bytes.len() > INLINE_MAX
            {
                staged += bytes.len();
                if let Some(data) = self.stage(&Upload::bytes(bytes), &mut tmp) {
                    self.tx.push(&Cmd::UpdateSubresource {
                        id,
                        subresource,
                        dst_box,
                        row_pitch,
                        depth_pitch,
                        data,
                    });
                }
                continue;
            }
            self.tx.push(&Raw {
                op,
                payload: &rec[RECORD_HEADER..],
            });
        }
        self.scratch = tmp;
        staged
    }

    /// The last step of a splice in spans: the chunk's inline constant buffers and counters are
    /// taken over, and the compute state the consumer has is unknown from here on.
    pub fn splice_end(&mut self, out: &ChunkOut) {
        self.cb_changed();
        for (id, bytes) in &out.inline {
            let Some(c) = self.inline_cbs.get_mut(id) else {
                // materialised here since the chunk copied it: the executor's buffer takes
                // the chunk's contents
                self.update_buffer(*id, 0, bytes);
                continue;
            };
            let n = bytes.len().min(c.bytes.len());
            c.bytes[..n].copy_from_slice(&bytes[..n]);
            c.version += 1;
            let id = *id;
            self.mark_cbs_bound_to(id);
        }
        for id in &out.materialized {
            if self.inline_cbs.remove(id).is_some() {
                self.materialized += 1;
                for s in 0..STAGES {
                    for slot in 0..CBS {
                        if self.sent_cbs[s][slot].buffer == *id {
                            self.sent_cbs[s][slot] = Cb::default();
                            self.dirty_cbs[s] |= 1 << slot;
                        }
                    }
                }
            }
        }
        self.uav_writes += out.uav_writes;
        self.skipped_draws += out.skipped_draws;
        self.inline_updates += out.inline_updates;
        self.inline_sends += out.inline_sends;
        self.update_bytes += out.update_bytes;
        self.a8_refused_draws += out.a8_refused_draws;
        self.sent_cs = Compute::UNKNOWN;
        // an asynchronous executor gets long splices early, as at a pass end
        if self.tx.asynk.is_some()
            && self.tx.commands - self.tx.kicked_commands >= ASYNC_BATCH_COMMANDS
        {
            self.tx.commit_kick();
        }
    }

    /// D3D11 mode: the device recorder writes inline constant buffer `id` at this point of the
    /// stream (a deferred Map of it, done at the splice): this chunk's later sends of it are
    /// patched. False (nothing changed): `id` is not an inline buffer, or this is no D3D11 chunk.
    pub fn chunk_external_write(&mut self, id: u32) -> bool {
        if !self.tx.chunk.as_ref().is_some_and(|k| k.d3d11) {
            return false;
        }
        self.chunk_pull_inline(id);
        let Some(c) = self.inline_cbs.get_mut(&id) else {
            return false;
        };
        c.version += 1;
        if let Some(k) = self.tx.chunk.as_mut() {
            k.external.insert(id);
        }
        self.mark_cbs_bound_to(id);
        true
    }

    /// D3D11 mode: a deferred list writes buffer `id` (a Map or UpdateSubresource): `parts`
    /// (offset, bytes), `whole` when they are all of its bytes. An inline buffer written whole,
    /// or in part when its contents here are the chunk's own, is written here
    /// ([`Write11::Own`]); written in part while its contents are the device's
    /// ([`Write11::Device`]), the device recorder writes it at the splice
    /// ([`Self::chunk_external_write`]).
    pub fn chunk_write11(
        &mut self,
        id: u32,
        whole: Option<&[u8]>,
        parts: &[(u32, Box<[u8]>)],
    ) -> Write11 {
        if !self.tx.chunk.as_ref().is_some_and(|k| k.d3d11) {
            return Write11::NotInline;
        }
        self.chunk_pull_inline(id);
        let Some(c) = self.inline_cbs.get(&id) else {
            return Write11::NotInline;
        };
        if let Some(b) = whole
            && b.len() == c.bytes.len()
        {
            self.update_buffer(id, 0, b);
            return Write11::Own;
        }
        let external = self.tx.chunk.as_ref().is_some_and(|k| k.is_external(id));
        if c.version > 0 && !external {
            for (off, b) in parts {
                self.update_buffer(id, *off, b);
            }
            return Write11::Own;
        }
        self.chunk_external_write(id);
        Write11::Device
    }

    /// Whether D3D11 stream-output targets are bound on the consumer.
    pub fn so_bound(&self) -> bool {
        self.so_bound
    }

    /// The byte offset in this chunk's records where the next record goes (a splice span ends
    /// or starts there). 0 on the device recorder.
    pub fn chunk_mark(&self) -> usize {
        self.tx.chunk.as_ref().map_or(0, |k| k.buf.len())
    }

    /// [`Self::chunk_mark`] after the open pass ends and pending clears go out: the stream is
    /// outside a pass there, as the device recorder believes it is between two spans.
    pub fn chunk_cut(&mut self) -> usize {
        self.end_pass();
        self.flush_clears();
        self.chunk_mark()
    }

    /// A step's position: [`Self::chunk_mark`] when the stream is outside a pass there (the
    /// splice may release the device recorder's lock at it: device records other threads make
    /// meanwhile cannot land in a pass the device recorder does not know is open), else
    /// [`Self::chunk_cut`]. True: it cut.
    pub fn chunk_mark_outside_pass(&mut self) -> (usize, bool) {
        if self.in_pass {
            (self.chunk_cut(), true)
        } else {
            (self.chunk_mark(), false)
        }
    }

    /// Whether this is a D3D11-mode chunk recorder ([`Cfg::for_d3d11`]).
    pub(super) fn is_chunk11(&self) -> bool {
        self.tx.chunk.as_ref().is_some_and(|k| k.d3d11)
    }

    /// Why this chunk is spoiled (None: it is not, or this is the device recorder).
    pub fn chunk_spoiled(&self) -> Option<&'static str> {
        self.tx.chunk.as_ref().and_then(|k| k.spoiled)
    }
}
