//! Indirect draws on the GPU (protocol 1.24, `Ext::DrawIndirect` / `Ext::DrawIndexedIndirect`):
//! the D3D11 argument layouts, the limits block the consumer's validation kernel reads, and
//! the reference model of that validation ([`admit_draw`], [`admit_indexed`]).
//!
//! Metal has no robust buffer access (an out-of-range vertex or index fetch is undefined), so
//! the consumer checks every direct draw on the CPU before it encodes it: the vertex and
//! instance ranges against the bound vertex buffers, the index range against the index
//! buffer and the index values (a scan of the draw's indices). An indirect draw's counts are
//! only on the GPU, so the consumer computes [`Limits`] from its bindings on the CPU (no
//! argument read) and a validation kernel applies the same rules on the GPU, writing the
//! arguments unchanged or, when the draw would read outside a buffer, with instance count 0
//! (nothing drawn, as the direct path drops such a draw). The kernel (vmmate-gpu
//! `exec/indirect.rs`) mirrors this module line by line; the host tests here pin the rules.
//!
//! Platform-free, no allocation: every number comes from the app (arguments, indices) or
//! the consumer (limits) and is checked in 64-bit arithmetic.

/// D3D11_DRAW_INSTANCED_INDIRECT_ARGS (= MTLDrawPrimitivesIndirectArguments).
pub const DRAW_LEN: u32 = 16;
/// D3D11_DRAW_INDEXED_INSTANCED_INDIRECT_ARGS (= MTLDrawIndexedPrimitivesIndirectArguments).
pub const DRAW_INDEXED_LEN: u32 = 20;
/// [`Limits::vertices`] when no per-vertex slot bounds the draw.
pub const NO_LIMIT: u32 = u32::MAX;
/// Vertex buffer slots (D3D11's input slots).
pub const SLOTS: usize = 16;

/// What the bindings allow a draw to read, computed by the consumer on the CPU. The kernel
/// reads it as `constant uint *` in this order ([`Limits::to_words`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Limits {
    /// Vertices the per-vertex slots can fetch (the smallest slot's [`elements`]);
    /// [`NO_LIMIT`] when the pipeline reads no per-vertex slot.
    pub vertices: u32,
    /// Indexed draws: indices from the index binding's offset to the end of the buffer.
    pub index_elems: u32,
    /// The index binding's offset in indices (its byte offset / [`Limits::index_size`]).
    pub index_base: u32,
    /// 2 or 4; 0 for a non-indexed draw.
    pub index_size: u32,
    /// 1 when the topology is a strip: the cut value (all ones) fetches no vertex.
    pub strip: u32,
    /// Per-instance slots in [`Limits::instances`].
    pub instance_slots: u32,
    /// (step rate, elements) of each per-instance slot the pipeline reads.
    pub instances: [[u32; 2]; SLOTS],
    /// Indexed draws: [1, lowest, highest] index from [`Limits::index_base`] to the end of
    /// the buffer, when the consumer knows them (a CPU-current index buffer, its scan
    /// cached per contents version); [0, 0, 0] when not. A draw reads a subrange, so
    /// these bounds passing admits it without scanning its indices.
    pub index_bounds: [u32; 3],
    /// D3D12 ExecuteIndirect's count gate (`crate::cmd::Ext::IndirectCount`): [1, index]
    /// when the draw runs only if the count buffer's value is greater than `index`
    /// ([`counted_in`]); [0, 0] for a draw without one.
    pub count_gate: [u32; 2],
    /// The command's work cap (`crate::cmd::Ext::IndirectCount`'s `work`; 0: none): a draw
    /// of more vertices or indices times instances runs nothing ([`within_work`]).
    pub work: u32,
    /// D3D12 ExecuteIndirect's per-call pass (`crate::cmd::Ext::IndirectCall`): [record stride,
    /// output stride] in u32 words. The kernel's threadgroup `g` validates the arguments
    /// `g` records on, writes them `g` output strides on and gates them as position
    /// `count_gate[1] + g`; [0, 0] for one command ([`Limits::for_record`] is that rule).
    pub records: [u32; 2],
}

/// Words in [`Limits::to_words`].
pub const LIMIT_WORDS: usize = 6 + 2 * SLOTS + 3 + 2 + 1 + 2;
/// The word of [`Limits::to_words`] where [`Limits::records`] starts (the kernel's `lim[44]`).
pub const RECORDS_WORD: usize = COUNT_GATE_WORD + 3;
/// The word of [`Limits::to_words`] where [`Limits::count_gate`] starts (the kernel's
/// `lim[41]`, `lim[42]`).
pub const COUNT_GATE_WORD: usize = 6 + 2 * SLOTS + 3;

impl Limits {
    /// The block as the kernel reads it (u32s, little-endian on every Apple GPU).
    pub fn to_words(&self) -> [u32; LIMIT_WORDS] {
        let mut w = [0u32; LIMIT_WORDS];
        w[..6].copy_from_slice(&[
            self.vertices,
            self.index_elems,
            self.index_base,
            self.index_size,
            self.strip,
            self.instance_slots,
        ]);
        for (i, [rate, n]) in self.instances.iter().enumerate() {
            w[6 + 2 * i] = *rate;
            w[7 + 2 * i] = *n;
        }
        w[6 + 2 * SLOTS..COUNT_GATE_WORD].copy_from_slice(&self.index_bounds);
        w[COUNT_GATE_WORD..COUNT_GATE_WORD + 2].copy_from_slice(&self.count_gate);
        w[COUNT_GATE_WORD + 2] = self.work;
        w[RECORDS_WORD..RECORDS_WORD + 2].copy_from_slice(&self.records);
        w
    }

    /// The limits threadgroup `g` of a per-call pass applies: the same bindings and work cap,
    /// the gate at position `count_gate[1] + g` (wrapping, as the kernel adds).
    pub fn for_record(&self, g: u32) -> Limits {
        Limits {
            count_gate: [self.count_gate[0], self.count_gate[1].wrapping_add(g)],
            records: [0, 0],
            ..*self
        }
    }

    /// Adds a per-instance slot (false: all [`SLOTS`] taken).
    pub fn push_instance_slot(&mut self, rate: u32, elements: u32) -> bool {
        let Some(s) = self.instances.get_mut(self.instance_slots as usize) else {
            return false;
        };
        *s = [rate, elements];
        self.instance_slots += 1;
        true
    }
}

/// Elements of `need` bytes a vertex buffer binding can fetch at `stride` from byte
/// `offset` of a `len`-byte buffer: element `i` is read at `offset + i * stride` and must
/// end inside the buffer (the consumer's direct-draw check). Stride 0 reads one element
/// whatever the index ([`NO_LIMIT`] if it fits). Clamped to [`NO_LIMIT`] (the check only
/// gets stricter).
pub fn elements(len: u64, offset: u32, stride: u32, need: u32) -> u32 {
    let Some(room) = len.checked_sub(u64::from(offset) + u64::from(need)) else {
        return 0;
    };
    if stride == 0 {
        return NO_LIMIT;
    }
    (room / u64::from(stride) + 1).min(u64::from(NO_LIMIT)) as u32
}

/// D3D11_DRAW_INSTANCED_INDIRECT_ARGS.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Draw {
    pub vertices: u32,
    pub instances: u32,
    pub start_vertex: u32,
    pub start_instance: u32,
}

/// D3D11_DRAW_INDEXED_INSTANCED_INDIRECT_ARGS.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DrawIndexed {
    pub indices: u32,
    pub instances: u32,
    pub start_index: u32,
    pub base_vertex: i32,
    pub start_instance: u32,
}

fn word(b: &[u8], i: usize) -> Option<u32> {
    let w = b.get(i * 4..i * 4 + 4)?;
    Some(u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
}

impl Draw {
    /// From [`DRAW_LEN`] bytes (None: fewer).
    pub fn parse(b: &[u8]) -> Option<Draw> {
        Some(Draw {
            vertices: word(b, 0)?,
            instances: word(b, 1)?,
            start_vertex: word(b, 2)?,
            start_instance: word(b, 3)?,
        })
    }

    /// Draws nothing (no vertices or no instances): the D3D11 readback route skips it
    /// (vmmate-d3d `indirect_draw_args`) and the executor compiles no pipeline for it
    /// (`exec/indirect.rs` `args_empty`). One rule for both.
    pub fn is_empty(&self) -> bool {
        self.vertices == 0 || self.instances == 0
    }
}

impl DrawIndexed {
    /// From [`DRAW_INDEXED_LEN`] bytes (None: fewer).
    pub fn parse(b: &[u8]) -> Option<DrawIndexed> {
        Some(DrawIndexed {
            indices: word(b, 0)?,
            instances: word(b, 1)?,
            start_index: word(b, 2)?,
            base_vertex: word(b, 3)? as i32,
            start_instance: word(b, 4)?,
        })
    }

    /// Draws nothing (no indices or no instances), as [`Draw::is_empty`].
    pub fn is_empty(&self) -> bool {
        self.indices == 0 || self.instances == 0
    }
}

/// Whether command `index` of a D3D12 ExecuteIndirect call runs when its count buffer holds
/// `count`: D3D12 runs min(count, MaxCommandCount) commands, and the producer sends at most
/// MaxCommandCount of them, so the consumer only compares the position with the count. The
/// kernels' rule (`exec/indirect.rs` and the counted group clamp in `compute.rs`).
pub fn counted_in(count: u32, index: u32) -> bool {
    index < count
}

/// Whether a command's work, the product of `dims` (vertices or indices and instances, or
/// the three thread group counts), is within the cap `work` (0: no cap). The kernels' rule:
/// the producer gives every command of a call an equal share of the call's budget, so a
/// call's total stays within it however its records are written.
pub fn within_work(work: u32, dims: &[u32]) -> bool {
    let product = dims
        .iter()
        .try_fold(1u64, |p, &d| p.checked_mul(u64::from(d)));
    work == 0 || product.is_some_and(|p| p <= u64::from(work))
}

/// Whether a draw with limits `l` and arguments (`count` vertices or indices, `instances`)
/// runs at all when the count buffer holds `value` (no count gate: any value): the gate and
/// the work cap apply before, and independently of, [`admit_draw`] and [`admit_indexed`],
/// whose drop they share (instance count 0).
pub fn gated_in(l: &Limits, value: u32, count: u32, instances: u32) -> bool {
    (l.count_gate[0] == 0 || counted_in(value, l.count_gate[1]))
        && within_work(l.work, &[count, instances])
}

/// Every per-instance slot holds instance `start + (count - 1) / rate` (`count` > 0).
fn instances_fit(l: &Limits, count: u32, start: u32) -> bool {
    let n = (l.instance_slots as usize).min(SLOTS);
    l.instances[..n].iter().all(|&[rate, elems]| {
        u64::from(start) + u64::from(count - 1) / u64::from(rate.max(1)) < u64::from(elems)
    })
}

/// Whether a non-indexed indirect draw reads only inside its buffers (an empty draw does:
/// it reads nothing).
pub fn admit_draw(a: &Draw, l: &Limits) -> bool {
    if a.vertices == 0 || a.instances == 0 {
        return true;
    }
    let last = u64::from(a.start_vertex) + u64::from(a.vertices - 1);
    (l.vertices == NO_LIMIT || last < u64::from(l.vertices))
        && instances_fit(l, a.instances, a.start_instance)
}

/// The largest index of `size` bytes that fetches a vertex (in a strip the cut value
/// fetches none: Metal restarts there).
pub fn max_index(size: u32, strip: bool) -> u64 {
    let all: u64 = if size == 2 { 0xffff } else { 0xffff_ffff };
    all - u64::from(strip)
}

/// (min, max) of the indices `start..start + count` past the binding's base (in range,
/// checked by the caller) of `indices` (the whole index buffer), skipping the cut value in
/// strips; None when no index fetches a vertex. The kernel's scan.
fn scan(indices: &[u8], l: &Limits, start: u32, count: u32) -> Option<(u32, u32)> {
    let size = l.index_size as usize;
    let cut = if size == 2 { 0xffff } else { u32::MAX };
    let first = u64::from(l.index_base) + u64::from(start);
    let mut r: Option<(u32, u32)> = None;
    for i in 0..u64::from(count) {
        let at = usize::try_from((first + i) * size as u64).ok()?;
        let b = indices.get(at..at + size)?;
        let v = if size == 2 {
            u32::from(u16::from_le_bytes([b[0], b[1]]))
        } else {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        };
        if l.strip != 0 && v == cut {
            continue;
        }
        r = Some(r.map_or((v, v), |(lo, hi)| (lo.min(v), hi.max(v))));
    }
    r
}

/// Whether an indexed indirect draw reads only inside its buffers: its indices inside the
/// index buffer (`indices`: the whole buffer; [`Limits::index_elems`] counted from
/// [`Limits::index_base`]), every index plus the base vertex inside the per-vertex slots,
/// and its instances inside the per-instance slots.
pub fn admit_indexed(a: &DrawIndexed, l: &Limits, indices: &[u8]) -> bool {
    if a.indices == 0 || a.instances == 0 {
        return true;
    }
    let end = u64::from(a.start_index) + u64::from(a.indices);
    if !matches!(l.index_size, 2 | 4)
        || end > u64::from(l.index_elems)
        || (u64::from(l.index_base) + end) * u64::from(l.index_size) > indices.len() as u64
    {
        return false;
    }
    if !instances_fit(l, a.instances, a.start_instance) {
        return false;
    }
    if l.vertices == NO_LIMIT {
        return true;
    }
    let bv = i64::from(a.base_vertex);
    let cap = i64::from(l.vertices);
    // every index the type can hold fits: no scan (the common 16-bit case)
    if bv >= 0 && max_index(l.index_size, l.strip != 0) as i64 + bv < cap {
        return true;
    }
    // the whole buffer's indices fit: no scan (a static index buffer)
    let [known, lo, hi] = l.index_bounds;
    if known != 0 && i64::from(lo) + bv >= 0 && i64::from(hi) + bv < cap {
        return true;
    }
    match scan(indices, l, a.start_index, a.indices) {
        None => true,
        Some((lo, hi)) => i64::from(lo) + bv >= 0 && i64::from(hi) + bv < cap,
    }
}

#[cfg(test)]
mod tests;
