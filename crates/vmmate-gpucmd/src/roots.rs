//! D3D12 ExecuteIndirect root arguments on the GPU (protocol 1.34: `Ext::BufferVa`,
//! `Ext::IndirectCall`, `Ext::IndirectCallEnd`; docs/designs/d3d12-gpu-indirect.md phase 2).
//!
//! A command signature may set root constants or a root CBV in every record. The producer never
//! reads the records; it sends the call's root ops ([`Op`]: where each argument sits in a record,
//! the parameter's current constants, and the constant buffer slot each stage reads it from).
//! The consumer sizes one region per op from what its bound shaders read ([`layout`]), fills
//! every record's regions with one compute kernel ([`fill_region`] is its reference model; the
//! kernel in vmmate-gpu `exec/roots.rs` mirrors it line by line), and binds record `i`'s
//! regions before the record's gated command. A root CBV holds a D3D12 GPU virtual address, which
//! the kernel resolves through the table of buffer ranges the producer registered
//! ([`Registry`], [`find`]).
//!
//! Platform-free. Every number here comes from the app (records, addresses) or the producer
//! (ops, ranges) and is untrusted on the consumer: [`decode`] and [`check`] bound them before
//! anything is sized or read.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

/// Root ops one call carries at most (a root signature holds 64 DWORDs; a real signature sets
/// one to four per record).
pub const MAX_OPS: usize = 16;
/// Constants one root parameter holds at most (the root signature's 64 DWORDs).
pub const MAX_BASE: u32 = 64;
/// Stages an op binds into, in this order: vertex, pixel, geometry, hull, domain, compute.
pub const STAGES: usize = 6;
/// A stage the op does not bind into.
pub const NO_SLOT: u8 = 0xFF;
/// Constant buffer slots per stage (D3D11's 14).
pub const SLOTS: u8 = 14;
/// Words of an op's header ([`encode`]): kind and base length, record offset, dest, num, and
/// the six slots in two words.
pub const OP_WORDS: usize = 6;
/// Words one `Ext::IndirectCall` op list holds at most.
pub const MAX_OP_WORDS: u32 = (MAX_OPS * OP_WORDS) as u32 + MAX_OPS as u32 * MAX_BASE;
/// Records one call fills at most (vmmate-d3d12's `MAX_COMMANDS`).
pub const MAX_RECORDS: u32 = 1 << 16;
/// Region alignment in the scratch (a constant buffer offset Metal takes on every GPU family).
pub const REGION_ALIGN: u32 = 256;
/// Bytes a shader reads from one constant buffer at most (4096 vectors).
pub const MAX_NEED: u32 = 1 << 16;
/// Scratch bytes one call takes at most on the GPU route (the consumer's CPU route past it).
pub const MAX_SCRATCH: u64 = 16 << 20;
/// A root CBV's offset into its buffer must be a multiple of this (the replay leaves a CBV
/// that is not unbound; D3D12 requires 256).
pub const CBV_ALIGN: u64 = 16;
/// Op kinds (word 0, low byte).
pub const KIND_CONSTANTS: u32 = 0;
pub const KIND_CBV: u32 = 1;
/// Buffer ranges the consumer's table holds at most: every fill makes each of them resident
/// (`useResources`), so this bounds a fill's encode cost; a device with more live buffers
/// takes the CPU route for root CBVs (vmmate-d3d12 `CpuRoute::RootBuffers`).
pub const MAX_ENTRIES: usize = 1 << 12;

/// What one root argument of a record is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// Root constants: the record holds `num` words for words `dest..dest + num` of the
    /// parameter; `base` is the parameter's values as the list set them (its length is the
    /// parameter's count, at most [`MAX_BASE`]), which the record's words replace.
    Constants { dest: u32, num: u32, base: Vec<u32> },
    /// A root CBV: the record holds its GPU virtual address (8 bytes, only 4-aligned).
    Cbv,
}

/// One root argument of the call's records: its kind, its byte offset in a record, and the
/// constant buffer slot each stage ([`STAGES`] order) reads it from ([`NO_SLOT`]: none).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Op {
    pub kind: Kind,
    pub at: u32,
    pub slots: [u8; STAGES],
}

impl Op {
    /// Bytes of the record the op reads.
    pub fn bytes(&self) -> u32 {
        match &self.kind {
            Kind::Constants { num, .. } => num.saturating_mul(4),
            Kind::Cbv => 8,
        }
    }

    /// Words of its region the op itself fills (the parameter's constants; 0 for a CBV).
    pub fn own_words(&self) -> u32 {
        match &self.kind {
            Kind::Constants { base, .. } => base.len() as u32,
            Kind::Cbv => 0,
        }
    }
}

/// The op list as `Ext::IndirectCall` carries it: per op [`OP_WORDS`] header words, then
/// its base constants.
pub fn encode(ops: &[Op]) -> Vec<u32> {
    let mut w = Vec::new();
    for op in ops {
        let (kind, dest, num, base): (u32, u32, u32, &[u32]) = match &op.kind {
            Kind::Constants { dest, num, base } => (KIND_CONSTANTS, *dest, *num, base),
            Kind::Cbv => (KIND_CBV, 0, 0, &[]),
        };
        let s = op.slots.map(u32::from);
        w.push(kind | (base.len() as u32) << 8);
        w.push(op.at);
        w.push(dest);
        w.push(num);
        w.push(s[0] | s[1] << 8 | s[2] << 16 | s[3] << 24);
        w.push(s[4] | s[5] << 8);
        w.extend_from_slice(base);
    }
    w
}

/// The op list of an `Ext::IndirectCall`: up to [`MAX_OPS`] well-formed ops that use every
/// word (constants inside their parameter, record offsets 4-aligned, slots below [`SLOTS`]);
/// empty for a signature without root arguments.
pub fn decode(w: &[u32]) -> Result<Vec<Op>, &'static str> {
    let mut ops = Vec::new();
    let mut at = 0usize;
    while at < w.len() {
        if ops.len() == MAX_OPS {
            return Err("too many root ops");
        }
        let h = w.get(at..at + OP_WORDS).ok_or("root op header")?;
        let (kind, nbase) = (h[0] & 0xff, h[0] >> 8);
        if nbase > MAX_BASE {
            return Err("root constants past 64");
        }
        let base = w
            .get(at + OP_WORDS..at + OP_WORDS + nbase as usize)
            .ok_or("root op base")?;
        at += OP_WORDS + nbase as usize;
        if h[5] >> 16 != 0 {
            return Err("root op slots");
        }
        let mut slots = [NO_SLOT; STAGES];
        for (i, s) in slots.iter_mut().enumerate() {
            let v = (if i < 4 {
                h[4] >> (8 * i)
            } else {
                h[5] >> (8 * (i - 4))
            } & 0xff) as u8;
            if v != NO_SLOT && v >= SLOTS {
                return Err("root op slot");
            }
            *s = v;
        }
        if !h[1].is_multiple_of(4) {
            return Err("root op offset");
        }
        let kind = match kind {
            KIND_CONSTANTS => {
                let (dest, num) = (h[2], h[3]);
                if num == 0 || dest.checked_add(num).is_none_or(|e| e > nbase) {
                    return Err("root constants range");
                }
                Kind::Constants {
                    dest,
                    num,
                    base: base.to_vec(),
                }
            }
            KIND_CBV if nbase == 0 && h[2] == 0 && h[3] == 0 => Kind::Cbv,
            _ => return Err("root op kind"),
        };
        ops.push(Op {
            kind,
            at: h[1],
            slots,
        });
    }
    Ok(ops)
}

/// The consumer's bounds on a call before it sizes or reads anything: `first` and `stride`
/// 4-aligned, at most [`MAX_RECORDS`] records, the command (`cmd_end`: its arguments' end in
/// the record) and every op inside the stride, and every record's arguments inside the
/// argument buffer of `args_len` bytes (u64 arithmetic).
pub fn check(
    ops: &[Op],
    first: u32,
    stride: u32,
    n: u32,
    cmd_end: u32,
    args_len: u64,
) -> Result<(), &'static str> {
    if !first.is_multiple_of(4) || !stride.is_multiple_of(4) || stride == 0 {
        return Err("root records offset or stride");
    }
    if n > MAX_RECORDS {
        return Err("root records count");
    }
    if cmd_end > stride {
        return Err("command past the stride");
    }
    let mut end = cmd_end;
    for op in ops {
        let e = op.at.checked_add(op.bytes()).ok_or("root op end")?;
        if e > stride {
            return Err("root op past the stride");
        }
        end = end.max(e);
    }
    if n == 0 {
        return Ok(());
    }
    let last = u64::from(n - 1) * u64::from(stride) + u64::from(first) + u64::from(end);
    if last > args_len {
        return Err("root records past the argument buffer");
    }
    // (the kernels index records in 32 bits)
    if last > u64::from(u32::MAX) {
        return Err("root records past 4 GiB");
    }
    Ok(())
}

/// Where one op's region sits in a record's block, and the words the kernel writes there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub offset: u32,
    pub words: u32,
}

/// The scratch of one call: a block of regions per record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub regions: Vec<Region>,
    /// Bytes per record (a multiple of [`REGION_ALIGN`]).
    pub block: u32,
    /// Bytes of the whole scratch (n x block).
    pub bytes: u64,
}

impl Layout {
    /// Byte offset of record `i`'s region `k` in the scratch.
    pub fn at(&self, i: u32, k: usize) -> u64 {
        u64::from(i) * u64::from(self.block) + u64::from(self.regions[k].offset)
    }
}

/// The scratch for `n` records of `ops`, `needs[k]` being the bytes the bound shaders read
/// from op `k`'s constant buffer (the largest over its stages; clamped to [`MAX_NEED`]). Each
/// region holds at least the op's own words and at least one vector, 256-aligned. None past
/// [`MAX_SCRATCH`] (the consumer's CPU route then).
pub fn layout(ops: &[Op], needs: &[u32], n: u32) -> Option<Layout> {
    let mut regions = Vec::with_capacity(ops.len());
    let mut block = 0u32;
    for (k, op) in ops.iter().enumerate() {
        let need = needs.get(k).copied().unwrap_or(0).min(MAX_NEED);
        let bytes = need.max(op.own_words() * 4).max(16).next_multiple_of(16);
        regions.push(Region {
            offset: block,
            words: bytes / 4,
        });
        block = block.checked_add(bytes.next_multiple_of(REGION_ALIGN))?;
    }
    let bytes = u64::from(n).checked_mul(u64::from(block))?;
    (bytes <= MAX_SCRATCH).then_some(Layout {
        regions,
        block,
        bytes,
    })
}

/// One registered buffer range as the kernel reads it: the D3D12 virtual address, the bytes
/// the range covers, and the buffer's GPU address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VaEntry {
    pub va: u64,
    pub len: u64,
    pub addr: u64,
}

/// Words per table entry: va, len, addr (low then high word each), two padding words.
pub const ENTRY_WORDS: usize = 8;

impl VaEntry {
    pub fn words(&self) -> [u32; ENTRY_WORDS] {
        let s = |v: u64| [v as u32, (v >> 32) as u32];
        let (a, b, c) = (s(self.va), s(self.len), s(self.addr));
        [a[0], a[1], b[0], b[1], c[0], c[1], 0, 0]
    }
}

/// The kernel's lookup: the last entry starting at or below `va` in `entries` (sorted by
/// `va`, disjoint), when it contains `va`.
pub fn find(entries: &[VaEntry], va: u64) -> Option<usize> {
    let (mut lo, mut hi) = (0usize, entries.len());
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if entries[mid].va <= va {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let i = lo.checked_sub(1)?;
    (va - entries[i].va < entries[i].len).then_some(i)
}

/// What a root CBV at `va` reads: its GPU address and the bytes from there to its range's
/// end in whole 16-byte vectors (the replay binds whole vectors: vmmate-d3d12
/// `footprint::root_cbv_window`); None when no range holds it or its offset is not a multiple
/// of [`CBV_ALIGN`].
pub fn cbv_source(entries: &[VaEntry], va: u64) -> Option<(u64, u64)> {
    let e = entries[find(entries, va)?];
    let off = va - e.va;
    off.is_multiple_of(CBV_ALIGN)
        .then(|| (e.addr.wrapping_add(off), (e.len - off) / 16 * 16))
}

/// The record's u32 at byte `at` (0 past its end: [`check`] keeps the kernel inside).
pub fn record_word(rec: &[u8], at: u32) -> u32 {
    let a = at as usize;
    rec.get(a..a + 4)
        .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// The `words` words the kernel writes into op `op`'s region for the record whose bytes
/// start at `rec`: constants are the record's words over the base over zeros; a root CBV
/// copies what its address holds (`read` reads the u32 at a GPU address) up to the last whole
/// vector of its range and zeros past it, or zeros when the address resolves nowhere.
pub fn fill_region(
    op: &Op,
    words: u32,
    rec: &[u8],
    entries: &[VaEntry],
    read: impl Fn(u64) -> u32,
) -> Vec<u32> {
    match &op.kind {
        Kind::Constants { dest, num, base } => (0..words)
            .map(|w| {
                if w >= *dest && w - dest < *num {
                    record_word(rec, op.at + 4 * (w - dest))
                } else {
                    base.get(w as usize).copied().unwrap_or(0)
                }
            })
            .collect(),
        Kind::Cbv => {
            let va =
                u64::from(record_word(rec, op.at)) | u64::from(record_word(rec, op.at + 4)) << 32;
            let (addr, avail) = cbv_source(entries, va).unwrap_or((0, 0));
            let have = u64::from(words).min(avail / 4) as u32;
            (0..words)
                .map(|w| {
                    if w < have {
                        read(addr + 4 * u64::from(w))
                    } else {
                        0
                    }
                })
                .collect()
        }
    }
}

/// Words of the kernel's header block ([`kernel_words`]) before the ops.
pub const HEADER_WORDS: usize = 8;
/// Words per op in the kernel's block.
pub const KERNEL_OP_WORDS: usize = 8;

/// The block the fill kernel reads (`device const uint *`): the header (records, stride,
/// block and record words in u32 units, ops, table entries), then per op its kind, record
/// word, dest, num, region word, region words, the word its base starts at and the base's
/// length, then every op's base words. The kernel takes record `g.x`, op `g.y`.
pub fn kernel_words(ops: &[Op], layout: &Layout, n: u32, stride: u32, entries: u32) -> Vec<u32> {
    let mut w = Vec::with_capacity(HEADER_WORDS + ops.len() * KERNEL_OP_WORDS);
    w.extend_from_slice(&[
        n,
        stride / 4,
        layout.block / 4,
        ops.len() as u32,
        entries,
        0,
        0,
        0,
    ]);
    let mut base_at = (HEADER_WORDS + ops.len() * KERNEL_OP_WORDS) as u32;
    let mut bases = Vec::new();
    for (op, r) in ops.iter().zip(&layout.regions) {
        let (kind, dest, num, base): (u32, u32, u32, &[u32]) = match &op.kind {
            Kind::Constants { dest, num, base } => (KIND_CONSTANTS, *dest, *num, base),
            Kind::Cbv => (KIND_CBV, 0, 0, &[]),
        };
        w.extend_from_slice(&[
            kind,
            op.at / 4,
            dest,
            num,
            r.offset / 4,
            r.words,
            base_at,
            base.len() as u32,
        ]);
        base_at += base.len() as u32;
        bases.extend_from_slice(base);
    }
    w.extend_from_slice(&bases);
    w
}

/// The consumer's registered buffer ranges (`Ext::BufferVa`): D3D12 virtual address to buffer
/// object, disjoint, at most [`MAX_ENTRIES`]. A buffer holds one range; registering it again
/// moves it, and its destruction removes it.
#[derive(Debug, Default, Clone)]
pub struct Registry {
    by_va: BTreeMap<u64, (u64, u32)>,
    by_id: BTreeMap<u32, u64>,
    /// Bumped by every change (the consumer rebuilds its table when it moved).
    pub version: u64,
}

impl Registry {
    /// Registers `id`'s range: false (nothing changed) when it is empty, wraps, overlaps another
    /// buffer's range or the table is full.
    pub fn insert(&mut self, id: u32, va: u64, len: u64) -> bool {
        let Some(end) = va.checked_add(len) else {
            return false;
        };
        if len == 0 || id == 0 {
            return false;
        }
        let old = self.by_id.get(&id).copied();
        // the other buffers' ranges are disjoint, so sorted by start they are sorted by end:
        // the last one starting before `end` is the only one that can reach past `va`
        let clash = self
            .by_va
            .range(..end)
            .rev()
            .find(|(_, (_, owner))| *owner != id)
            .is_some_and(|(&s, &(l, _))| s + l > va);
        if clash || (old.is_none() && self.by_id.len() >= MAX_ENTRIES) {
            return false;
        }
        if let Some(o) = old {
            self.by_va.remove(&o);
        }
        self.by_va.insert(va, (len, id));
        self.by_id.insert(id, va);
        self.version += 1;
        true
    }

    /// Whether `id` has a range.
    pub fn contains(&self, id: u32) -> bool {
        self.by_id.contains_key(&id)
    }

    /// Removes `id`'s range (false: it had none).
    pub fn remove(&mut self, id: u32) -> bool {
        let Some(va) = self.by_id.remove(&id) else {
            return false;
        };
        self.by_va.remove(&va);
        self.version += 1;
        true
    }

    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    /// (va, len, id) by address.
    pub fn iter(&self) -> impl Iterator<Item = (u64, u64, u32)> + '_ {
        self.by_va.iter().map(|(&va, &(len, id))| (va, len, id))
    }
}

#[cfg(test)]
mod tests;
