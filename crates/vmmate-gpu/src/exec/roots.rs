//! D3D12 ExecuteIndirect calls on the GPU (protocol 1.34, `Ext::IndirectCall`, lane
//! d3d12-indirect-rootargs, docs/designs/d3d12-gpu-indirect.md phase 2).
//!
//! The producer sends a call header before the call's first gated command: the argument
//! buffer, where the records are (`first`, `stride`, `n`), the command's offset in a record
//! (`at`) and the root ops of its signature ([`vmmate_gpucmd::roots`]: root constants over the
//! parameter's current values, root CBV addresses, and the constant buffer slot each stage
//! reads them from). The records are never read on the CPU.
//!
//! Per chunk of records (all of them unless the root blocks pass
//! [`vmmate_gpucmd::roots::MAX_SCRATCH`]) the executor runs, on its own command buffer (one
//! render pass split per chunk, not per record):
//! - with root ops, one fill dispatch ([`FILL`], record x op threadgroups) that writes every
//!   record's root blocks into scratch, 256-aligned regions sized from what the bound shaders
//!   read. A root CBV's address is looked up in the table of buffer ranges the producer
//!   registered (`Ext::BufferVa`, clamped to their buffers) and its bytes are copied up to the
//!   range's last whole vector; an address no range holds, or not 16-aligned, reads zeros. The
//!   kernel mirrors `vmmate_gpucmd::roots::fill_region` line by line. It is built when the
//!   executor starts; when that fails the GPU hello lacks `INDIRECT_ROOTS` and producers keep
//!   such calls on their CPU route;
//! - for draws, one validation dispatch of the indirect-draw kernel over every record of the
//!   chunk (`exec/indirect.rs`, `Limits::records`) instead of one per draw.
//!
//! Each gated command then binds its record's regions where its stages read the root
//! parameters ([`Executor::call_record`]); the slots get back what they held at the call's end
//! (`Ext::IndirectCallEnd`, a new header, or an indirect command outside any call). The header
//! is checked before anything is sized or read (`roots::check`), and a command that is not its
//! call's record runs nothing.
//!
//! The table holds the registered buffers (their GPU addresses and an `Arc` each) only until
//! one of them is destroyed or renamed: the table is then released once the GPU is done with
//! it and rebuilt at the next fill, so it never keeps a destroyed buffer alive and never pins
//! one (a rename keeps working). Every Ext record runs on the executor's
//! one thread, destruction included, so this takes no lock.

use crate::bind::{Buf, Cb};
use crate::{ExecError, Executor};
use std::sync::Arc;
use vmmate_gpucmd::roots::{self as gr, NO_SLOT, Op, VaEntry};
use vmmate_metal::{Buffer, ComputePipeline};

/// Threads per fill threadgroup (they stride through the region's words).
const FILL_THREADS: u32 = 64;
/// The fill kernel's buffer slots: records, scratch, kernel words, table.
const RECORDS_SLOT: u32 = 0;
const SCRATCH_SLOT: u32 = 1;
const WORDS_SLOT: u32 = 2;
const TABLE_SLOT: u32 = 3;
/// The compute stage in a root op's slots (`roots::STAGES` order: the graphics tables first,
/// in `bind`'s order).
const COMPUTE: usize = 5;

/// The fill kernel: threadgroup (record, op) writes the op's region of the record's block
/// (`vmmate_gpucmd::roots::{kernel_words, fill_region}`).
pub(crate) const FILL: &str = r#"#include <metal_stdlib>
using namespace metal;
// A registered buffer range (vmmate_gpucmd::roots::VaEntry::words): the D3D12 virtual
// address, the bytes it covers (clamped to the buffer), the buffer's GPU address (a device
// pointer member, as vmmate-dxil's root records VmmRecBuf carry theirs).
struct VaEntry {
    ulong va;
    ulong len;
    device const uint *addr;
    ulong pad;
};
// k: header (records, stride words, block words, ops, entries, 3 unused), then per op its
// kind, record word, dest, num, region word, region words, base word, base length.
kernel void vmm_root_fill(device const uint *rec [[buffer(0)]],
                          device uint *out [[buffer(1)]],
                          device const uint *k [[buffer(2)]],
                          device const VaEntry *tab [[buffer(3)]],
                          uint2 g [[threadgroup_position_in_grid]],
                          uint2 tp [[thread_position_in_threadgroup]],
                          uint2 tg [[threads_per_threadgroup]]) {
    // (the grid attributes share one type: Metal refuses scalars beside vectors; the
    // threadgroup is FILL_THREADS x 1, so x is the thread's index in it)
    uint t = tp.x, nt = tg.x;
    uint n = k[0], stride = k[1], block = k[2], nops = k[3], entries = k[4];
    if (g.x >= n || g.y >= nops) {
        return;
    }
    device const uint *o = k + 8 + g.y * 8;
    uint kind = o[0], at = o[1], dest = o[2], num = o[3], region = o[4], words = o[5];
    uint base_at = o[6], base_len = o[7];
    device const uint *r = rec + g.x * stride;
    device uint *dst = out + g.x * block + region;
    if (kind == 0u) {
        // constants: the record's words over the base over zeros
        for (uint w = t; w < words; w += nt) {
            uint v;
            if (w >= dest && w - dest < num) {
                v = r[at + (w - dest)];
            } else {
                v = w < base_len ? k[base_at + w] : 0u;
            }
            dst[w] = v;
        }
        return;
    }
    // a root CBV: the last range starting at or below the address, when it holds it and the
    // offset is 16-aligned; its bytes up to the range's last whole vector, zeros past it
    ulong va = ulong(r[at]) | (ulong(r[at + 1]) << 32);
    uint lo = 0, hi = entries;
    while (lo < hi) {
        uint mid = lo + (hi - lo) / 2;
        if (tab[mid].va <= va) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    device const uint *src = rec;
    ulong avail = 0;
    if (lo > 0) {
        ulong off = va - tab[lo - 1].va;
        if (off < tab[lo - 1].len && off % 16 == 0) {
            src = tab[lo - 1].addr + off / 4;
            avail = (tab[lo - 1].len - off) / 16 * 16;
        }
    }
    // (src is read only below have, 0 when the address resolved nowhere)
    uint have = uint(min(ulong(words), avail / 4));
    for (uint w = t; w < words; w += nt) {
        dst[w] = w < have ? src[w] : 0u;
    }
}
"#;

/// The executor's ExecuteIndirect call state.
#[derive(Default)]
pub(crate) struct Roots {
    /// Buffer ranges the producer registered (`Ext::BufferVa`).
    registry: gr::Registry,
    /// Buffers whose range the registry refused: root CBVs into them read zeros, so every fill
    /// with a root CBV counts while one is outstanding.
    refused: std::collections::HashSet<u32>,
    /// The table the fill kernel searches, made from `registry` at a version.
    table: Option<Table>,
    /// The fill kernel, built at executor start (None: it failed, logged; the GPU hello then
    /// lacks `INDIRECT_ROOTS`).
    kernel: Option<ComputePipeline>,
    /// The call being run (header received, end not yet).
    pub(crate) call: Option<Call>,
    /// A refusal was logged.
    logged: bool,
}

impl Roots {
    /// Buffer ranges registered now.
    pub(crate) fn registered(&self) -> usize {
        self.registry.len()
    }
}

struct Table {
    version: u64,
    words: Option<Buffer>,
    entries: u32,
    /// The buffers it names, kept (pinned) while it can be read, made resident per fill.
    bufs: Vec<Arc<Buf>>,
}

/// One ExecuteIndirect call (`Ext::IndirectCall`).
pub(crate) struct Call {
    pub(crate) args: Arc<Buf>,
    pub(crate) first: u32,
    pub(crate) stride: u32,
    pub(crate) n: u32,
    pub(crate) at: u32,
    ops: Vec<Op>,
    /// `roots::check` with the command's length, at the call's first command.
    checked: Option<bool>,
    pub(crate) chunk: Option<Chunk>,
    /// Constant buffer slots the call rebound and what they held: (stage, slot, binding).
    saved: Vec<(usize, usize, Cb)>,
}

/// The records `start..start + n` of a call, prepared together.
pub(crate) struct Chunk {
    pub(crate) start: u32,
    pub(crate) n: u32,
    /// The root blocks: their buffer (the chunk's own, from the pool), the chunk's offset in
    /// it, and their layout.
    blocks: Option<(Arc<Buf>, u32, gr::Layout)>,
    /// Draws: the validated arguments of every record (the chunk's own buffer from the pool,
    /// offset of the chunk's first).
    pub(crate) validated: Option<(Buffer, usize)>,
}

/// Whether command `index` with arguments at `offset` is record `index` of `n` records from
/// `first`, `stride` apart, the command at `at` of each (u64: no wrap).
fn holds(first: u32, stride: u32, n: u32, at: u32, index: u32, offset: u32) -> bool {
    index < n
        && u64::from(first) + u64::from(index) * u64::from(stride) + u64::from(at)
            == u64::from(offset)
}

impl Executor {
    /// Builds the fill kernel from `src` (the executor's start passes [`FILL`]; tests pass
    /// a source that fails). False, logged, when it does not build: the GPU hello then lacks
    /// `INDIRECT_ROOTS` and a call with root ops runs nothing (`indirect_roots_refused`).
    #[doc(hidden)]
    pub fn build_root_fill(&mut self, src: &str) -> bool {
        let _pool = vmmate_metal::Pool::new();
        let built = self.device.compile(src).and_then(|lib| {
            let k = self
                .device
                .new_compute_pipeline(&lib.function("vmm_root_fill")?)?;
            if k.max_threads() < FILL_THREADS as usize {
                return Err("thread group of 64 not available".to_string());
            }
            Ok(k)
        });
        let ok = built.is_ok();
        match built {
            Ok(k) => self.indirect.roots.kernel = Some(k),
            Err(m) => {
                eprintln!(
                    "vmmate-gpu: root fill kernel failed ({m}): ExecuteIndirect calls with root arguments take the CPU route"
                );
                self.indirect.roots.kernel = None;
            }
        }
        self.stats.indirect_root_fill_failed = u64::from(!ok);
        ok
    }

    /// Whether ExecuteIndirect calls with root arguments run here (the fill kernel built).
    pub fn root_fill_ready(&self) -> bool {
        self.indirect.roots.kernel.is_some()
    }

    /// Tests: the buffers the fill kernel's table holds (None: no table).
    #[doc(hidden)]
    pub fn root_table_buffers(&self) -> Option<usize> {
        self.indirect.roots.table.as_ref().map(|t| t.bufs.len())
    }

    /// Ext::BufferVa: buffer `buffer` holds the D3D12 virtual addresses `va..va + len`; with
    /// `len` 0 it no longer does (its D3D12 resource is gone while a descriptor keeps the
    /// buffer: dropped like a destroyed buffer's). Not pinned: a rename drops
    /// the table ([`Executor::root_buffer_moved`]). A refused range is counted per refusal
    /// (`indirect_roots_refused`), and every fill while one is outstanding too
    /// (`indirect_root_fills_incomplete`); the producer mirrors the table and refuses past its
    /// cap first, so only a broken producer gets here.
    pub(crate) fn buffer_va(
        &mut self,
        op: u16,
        buffer: u32,
        va: u64,
        len: u64,
    ) -> Result<(), ExecError> {
        if len == 0 {
            self.indirect.roots.refused.remove(&buffer);
            self.forget_buffer_va(buffer);
            return Ok(());
        }
        self.buffer(op, buffer)?;
        if self.indirect.roots.registry.insert(buffer, va, len) {
            self.indirect.roots.refused.remove(&buffer);
        } else {
            self.indirect.roots.refused.insert(buffer);
            self.stats.indirect_roots_refused += 1;
            self.roots_refused(
                "a buffer range that is empty, wraps, overlaps another or overflows the table",
            );
        }
        Ok(())
    }

    /// A destroyed buffer leaves the registry, and the table that names it goes (released
    /// once the GPU is done with it; rebuilt at the next fill).
    pub(crate) fn forget_buffer_va(&mut self, id: u32) {
        self.indirect.roots.refused.remove(&id);
        if self.indirect.roots.registry.remove(id) {
            self.drop_root_table();
        }
    }

    /// A buffer was renamed or grown during an indirect call: the call's argument buffer and
    /// the bindings it saved follow it, so its records still match their call and its end
    /// restores the live buffer, not the one replaced.
    pub(crate) fn roots_replace_saved(&mut self, old: &Arc<Buf>, new: &Arc<Buf>) {
        let Some(c) = self.indirect.roots.call.as_mut() else {
            return;
        };
        if Arc::ptr_eq(&c.args, old) {
            c.args = new.clone();
        }
        for (_, _, cb) in &mut c.saved {
            if let Cb::Buffer(b, _, _) = cb
                && Arc::ptr_eq(b, old)
            {
                *b = new.clone();
            }
        }
    }

    /// Buffer `id` got a new Metal buffer (renamed, or switched to producer memory): the
    /// table holding the old one's GPU address goes.
    pub(crate) fn root_buffer_moved(&mut self, id: u32) {
        if self.indirect.roots.registry.contains(id) {
            self.drop_root_table();
        }
    }

    fn drop_root_table(&mut self) {
        if let Some(old) = self.indirect.roots.table.take() {
            self.release_after_gpu(Box::new((old.words, old.bufs)));
        }
    }

    fn roots_refused(&mut self, what: &str) {
        if !self.indirect.roots.logged {
            self.indirect.roots.logged = true;
            const MORE: &str = "Stats::indirect_roots_refused; VMMATE_D3D12_GPU_INDIRECT_ROOTS";
            eprintln!("vmmate-gpu: ExecuteIndirect GPU route: {what} ({MORE})");
        }
    }

    /// Ext::IndirectCall: a call begins (an unfinished one ends first).
    #[allow(
        clippy::too_many_arguments,
        reason = "one argument per field of Ext::IndirectCall"
    )]
    pub(crate) fn indirect_call(
        &mut self,
        op: u16,
        args: u32,
        first: u32,
        stride: u32,
        n: u32,
        at: u32,
        ops: &[u32],
    ) -> Result<(), ExecError> {
        self.end_indirect_call();
        let ops = gr::decode(ops).map_err(|what| ExecError::BadValue { op, what })?;
        let args = self.buffer(op, args)?;
        self.stats.indirect_calls += 1;
        self.indirect.roots.call = Some(Call {
            args,
            first,
            stride,
            n,
            at,
            ops,
            checked: None,
            chunk: None,
            saved: Vec::new(),
        });
        Ok(())
    }

    /// A chunk is done: its buffers go back to the pool once every command encoded so far
    /// (each of its records' commands) completed.
    fn retire_chunk(&mut self, k: Chunk) {
        let serial = self.encoding_serial();
        if let Some((b, _, _)) = k.blocks {
            self.pool.retire_buf(serial, b);
        }
        if let Some((b, _)) = k.validated {
            self.pool.retire_raw(serial, b);
        }
    }

    /// Ext::IndirectCallEnd (and a new call's header): the slots the call rebound get back
    /// what they held.
    pub(crate) fn end_indirect_call(&mut self) {
        let Some(mut c) = self.indirect.roots.call.take() else {
            return;
        };
        if let Some(k) = c.chunk.take() {
            self.retire_chunk(k);
        }
        for (stage, slot, cb) in c.saved {
            if stage == COMPUTE {
                self.compute.set_cb(slot, cb);
            } else {
                self.bind.set_cb(stage, slot, cb);
            }
        }
    }

    /// Before a gated command (position `index` in its call, arguments at `offset` of `args`,
    /// `len` bytes): when a call is running, binds the command's record's root blocks (filling
    /// the chunk that holds it first). False: the command runs nothing (not the call's record
    /// `index`, the call failed its checks, or its root blocks could not be made). True
    /// without a call.
    pub(crate) fn call_record(
        &mut self,
        op: u16,
        index: Option<u32>,
        args: &Arc<Buf>,
        offset: u32,
        len: u32,
    ) -> Result<bool, ExecError> {
        let Some(index) = index else {
            // (an indirect command outside any call: a call still running ended before it)
            self.end_indirect_call();
            return Ok(true);
        };
        let Some(c) = self.indirect.roots.call.as_mut() else {
            return Ok(true);
        };
        let ok = *c.checked.get_or_insert_with(|| {
            gr::check(
                &c.ops,
                c.first,
                c.stride,
                c.n,
                c.at.saturating_add(len),
                c.args.len,
            )
            .is_ok()
        });
        if !ok || !Arc::ptr_eq(args, &c.args) || !holds(c.first, c.stride, c.n, c.at, index, offset)
        {
            self.stats.indirect_roots_refused += 1;
            self.roots_refused("a command outside its call's records ran nothing");
            return Ok(false);
        }
        if c.ops.is_empty() {
            return Ok(true);
        }
        if self.indirect.roots.kernel.is_none() {
            self.stats.indirect_roots_refused += 1;
            self.roots_refused("a call with root arguments while the fill kernel is not built");
            return Ok(false);
        }
        self.call_chunk(op, index)?;
        let Some(c) = self.indirect.roots.call.as_ref() else {
            return Ok(false);
        };
        let Some(k) = c.chunk.as_ref() else {
            return Ok(false);
        };
        let Some((scratch, base, layout)) = k.blocks.as_ref() else {
            return Ok(false);
        };
        let mut binds = Vec::new();
        for (n, o) in c.ops.iter().enumerate() {
            let Ok(at) = u32::try_from(layout.at(index - k.start, n) + u64::from(*base)) else {
                return Ok(false);
            };
            for (stage, &slot) in o.slots.iter().enumerate() {
                if slot != NO_SLOT {
                    binds.push((stage, usize::from(slot), at));
                }
            }
        }
        let scratch = scratch.clone();
        for (stage, slot, at) in binds {
            let cb = Cb::Buffer(scratch.clone(), at, 0);
            let old = if stage == COMPUTE {
                self.compute.replace_cb(slot, cb)
            } else {
                self.bind.replace_cb(stage, slot, cb)
            };
            if let Some(c) = self.indirect.roots.call.as_mut()
                && !c.saved.iter().any(|(s, n, _)| *s == stage && *n == slot)
            {
                c.saved.push((stage, slot, old));
            }
        }
        Ok(true)
    }

    /// Makes the running call's chunk the one holding record `index`: its records, and with
    /// root ops their blocks, filled on the GPU (one dispatch on the executor's command
    /// buffer, which ends an open render encoder).
    pub(crate) fn call_chunk(&mut self, op: u16, index: u32) -> Result<(), ExecError> {
        let Some(c) = self.indirect.roots.call.as_ref() else {
            return Ok(());
        };
        if c.chunk
            .as_ref()
            .is_some_and(|k| index >= k.start && index - k.start < k.n)
        {
            return Ok(());
        }
        if let Some(k) = self
            .indirect
            .roots
            .call
            .as_mut()
            .and_then(|c| c.chunk.take())
        {
            self.retire_chunk(k);
        }
        let Some(c) = self.indirect.roots.call.as_ref() else {
            return Ok(());
        };
        let rest = c.n.saturating_sub(index).max(1);
        let (n, blocks) = if c.ops.is_empty() {
            (rest, None)
        } else {
            let needs = self.root_needs(&c.ops);
            let one = gr::layout(&c.ops, &needs, 1).ok_or(ExecError::BadValue {
                op,
                what: "root blocks of one record past the scratch limit",
            })?;
            let n = rest
                .min((gr::MAX_SCRATCH / u64::from(one.block.max(1))) as u32)
                .max(1);
            (n, Some(self.fill_roots(op, index, n, &needs)?))
        };
        if let Some(c) = self.indirect.roots.call.as_mut() {
            c.chunk = Some(Chunk {
                start: index,
                n,
                blocks,
                validated: None,
            });
        }
        Ok(())
    }

    /// Bytes the bound shaders read from each op's constant buffer (the largest over the
    /// stages that read it).
    fn root_needs(&self, ops: &[Op]) -> Vec<u32> {
        let st = self.bind.state.as_ref();
        let shader = |stage: usize| match stage {
            0 => st.map(|s| s.vs.clone()),
            1 => st.and_then(|s| s.ps.clone()),
            2 => self.bind.gs.clone(),
            3 => self.bind.tess.as_ref().map(|t| t.0.clone()),
            4 => self.bind.tess.as_ref().map(|t| t.1.clone()),
            _ => self.compute.shader.clone(),
        };
        ops.iter()
            .map(|o| {
                (o.slots.iter().enumerate())
                    .filter(|(_, s)| **s != NO_SLOT)
                    .filter_map(|(stage, &s)| {
                        let sh = shader(stage)?;
                        let s = usize::from(s);
                        if sh.cbuffers & (1 << s) == 0 {
                            return None;
                        }
                        sh.cb_bytes.get(s).copied()
                    })
                    .max()
                    .unwrap_or(0)
            })
            .collect()
    }

    /// The fill dispatch for records `start..start + n` of the running call: the scratch
    /// (shared as a constant buffer source), the chunk's offset in it, and the layout.
    fn fill_roots(
        &mut self,
        op: u16,
        start: u32,
        n: u32,
        needs: &[u32],
    ) -> Result<(Arc<Buf>, u32, gr::Layout), ExecError> {
        let metal = |msg| ExecError::Metal { op, msg };
        let bad = |what| ExecError::BadValue { op, what };
        let Some(c) = self.indirect.roots.call.as_ref() else {
            return Err(ExecError::NoState { op });
        };
        // (root constants alone read no buffer: no table, nothing made resident)
        let cbvs = c.ops.iter().any(|o| o.kind == gr::Kind::Cbv);
        if cbvs {
            self.root_table(op)?;
        }
        let Some(c) = self.indirect.roots.call.as_ref() else {
            return Err(ExecError::NoState { op });
        };
        let layout =
            gr::layout(&c.ops, needs, n).ok_or(bad("root blocks past the scratch limit"))?;
        let table = self.indirect.roots.table.as_ref().filter(|_| cbvs);
        let entries = table.map_or(0, |t| t.entries);
        let words = gr::kernel_words(&c.ops, &layout, n, c.stride, entries);
        let words: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let records = u64::from(c.first) + u64::from(start) * u64::from(c.stride);
        let records = usize::try_from(records).map_err(|_| bad("root records offset"))?;
        let args = c.args.clone();
        let nops = c.ops.len() as u32;
        let len = usize::try_from(layout.bytes).map_err(|_| bad("root scratch size"))?;
        // the executor's own buffer (ends an open render encoder: one split per chunk)
        if self.encoder_open() {
            self.note_break(crate::tbdr::BreakCause::Compute);
            self.end_encoder();
            self.stats.indirect_splits += 1;
        }
        self.command_buffer();
        let (encoding, completed) = (self.encoding_serial(), self.completed);
        // the chunk's own buffer, retired by serial when the chunk is done (its records may be
        // drawn from later command buffers: a commit can come between them)
        let out = self.pool.take(&self.device, len.max(16)).map_err(metal)?;
        let at = 0;
        // (read by this dispatch only, encoded now)
        let (kw, kw_at) = self
            .indirect
            .scratch
            .upload(&self.device, &words, encoding, completed)
            .map_err(metal)?;
        // (not marked GPU-written: draws would wait for a bound constant buffer the GPU writes
        // before they pad it on the CPU, and these regions are as long as the shaders read, so
        // nothing reads them on the CPU; Metal, or G1's engine for a pooled untracked buffer,
        // orders the fill before the draws that read it)
        let scratch = Arc::new(Buf::new(out.clone(), out.len() as u64, 0));
        let Some(k) = self.indirect.roots.kernel.as_ref() else {
            return Err(ExecError::NoState { op });
        };
        let table = self.indirect.roots.table.as_ref().filter(|_| cbvs);
        let raws: Vec<_> = table.map_or(Vec::new(), |t| {
            t.bufs.iter().map(|b| b.buffer.raw()).collect()
        });
        self.stats.indirect_root_fill_buffers += raws.len() as u64;
        if cbvs && !self.indirect.roots.refused.is_empty() {
            self.stats.indirect_root_fills_incomplete += 1;
        }
        self.compute.all_dirty();
        let Some(cb) = self.cb.as_mut() else {
            return Err(ExecError::NoPass { op });
        };
        let e = cb.compute();
        e.set_pipeline(k);
        e.set_buffer(RECORDS_SLOT, &args.buffer, records)
            .map_err(metal)?;
        e.set_buffer(SCRATCH_SLOT, &out, 0).map_err(metal)?;
        e.set_buffer(WORDS_SLOT, &kw, kw_at).map_err(metal)?;
        e.set_buffer(
            TABLE_SLOT,
            table.and_then(|t| t.words.as_ref()).unwrap_or(&self.dummy),
            0,
        )
        .map_err(metal)?;
        // (the kernel reaches the table's buffers only through their GPU addresses)
        if !raws.is_empty() {
            e.use_resources(&raws, false);
        }
        e.dispatch((n, nops, 1), (FILL_THREADS, 1, 1));
        self.compute.all_dirty();
        self.stats.indirect_root_fills += 1;
        Ok((scratch, at, layout))
    }

    /// The fill kernel's table for the registry as it is now (rebuilt when it changed): each
    /// range clamped to its buffer, sorted by address.
    fn root_table(&mut self, op: u16) -> Result<(), ExecError> {
        let version = self.indirect.roots.registry.version;
        if self
            .indirect
            .roots
            .table
            .as_ref()
            .is_some_and(|t| t.version == version)
        {
            return Ok(());
        }
        let mut words: Vec<u32> = Vec::new();
        let mut bufs = Vec::new();
        let ranges: Vec<_> = self.indirect.roots.registry.iter().collect();
        for (va, len, id) in ranges {
            // (a destroyed buffer left the registry; an id that is not a buffer names nothing)
            let Ok(b) = self.buffer(op, id) else {
                continue;
            };
            let e = VaEntry {
                va,
                len: len.min(b.len),
                addr: b.buffer.gpu_address(),
            };
            words.extend_from_slice(&e.words());
            bufs.push(b);
        }
        let words = if words.is_empty() {
            None
        } else {
            let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            Some(
                self.device
                    .new_buffer_with_bytes(&bytes)
                    .map_err(|msg| ExecError::Metal { op, msg })?,
            )
        };
        // the old table may still be read by work in flight: released after it
        if let Some(old) = self.indirect.roots.table.take() {
            self.release_after_gpu(Box::new((old.words, old.bufs)));
        }
        self.stats.indirect_root_tables += 1;
        self.indirect.roots.table = Some(Table {
            version,
            entries: bufs.len() as u32,
            words,
            bufs,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::holds;

    #[test]
    fn a_command_is_its_records_own() {
        // records from byte 8, 24 apart, the command at byte 8 of each
        assert!(holds(8, 24, 4, 8, 0, 16));
        assert!(holds(8, 24, 4, 8, 3, 8 + 72 + 8));
        assert!(
            !holds(8, 24, 4, 8, 4, 8 + 96 + 8),
            "past the call's records"
        );
        assert!(!holds(8, 24, 4, 8, 1, 16), "another record's offset");
        assert!(!holds(u32::MAX, u32::MAX, 3, 0, 2, 0), "no wrap");
    }
}
