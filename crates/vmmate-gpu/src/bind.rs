//! D3D11 binding state (persists across passes, like a D3D11 immediate context) and the
//! per-draw path: validate what the draw reads, then push only dirty bindings to the
//! encoder. No heap allocation here.

use crate::ExecError;
use crate::a8border;
use crate::encode::{Enc, MeshStage};
use crate::pipeline::{InputLayout, MeshDraw, Pipeline, VERTEX_SLOTS};
use crate::shader::Shader;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use vmmate_dxbc::msl::{
    CBUFFER_SLOT_BASE, TEXTURE_RECORD_SLOT, UAV_BUFFER_SLOT_BASE, UAV_SIZES_SLOT,
    UAV_TEXTURE_SLOT_BASE,
};
use vmmate_dxil::msl::UAV_COUNTER_SLOT_BASE;
use vmmate_gpucmd::cmd::{Rect, Viewport};
use vmmate_metal::{
    Buffer, DepthStencilState, Device, IndexType, PixelFormat, Primitive, Sampler, StorageMode,
    Texture, TextureDesc, TextureType, TextureUsage,
};

pub const CB_SLOTS: usize = 14;
pub const SRV_SLOTS: usize = 128;
pub const SAMPLER_SLOTS: usize = 16;
/// UAV slots (pixel and compute stages; what the translator binds): u0-u15 (raw or typed)
/// and 16-31, typed UAVs a D3D12 compact layout numbers apart from the raw ones (protocol
/// 1.14).
pub const UAV_SLOTS: usize = vmmate_gpucmd::cmd::limits::UAVS as usize;
/// UAV slots that may hold raw/structured UAVs (buffer slots 0-15; sizes at `UAV_SIZES_SLOT`).
pub const RAW_UAV_SLOTS: usize = vmmate_gpucmd::cmd::limits::REGISTER_UAVS as usize;

/// The Metal texture slot of typed UAV slot `n`: u`n` and slot 16 + `n` (numbered apart)
/// both bind at `UAV_TEXTURE_SLOT_BASE + n` (a shader uses one numbering or the other).
pub fn uav_texture_slot(n: u8) -> u32 {
    UAV_TEXTURE_SLOT_BASE + u32::from(n) % vmmate_gpucmd::cmd::limits::TYPED_UAV_BASE
}
/// Binding tables per stage: 0 = vertex, 1 = pixel, 2 = geometry (bound only by
/// geometry shader draws, [`Bindings::prepare_mesh`]), 3 = hull, 4 = domain.
pub const STAGES: usize = 5;
/// The geometry stage's binding table.
pub const GS_STAGE: usize = 2;
/// The hull and domain stages' binding tables (bound only by tessellated draws, `tess.rs`).
pub const HS_STAGE: usize = 3;
pub const DS_STAGE: usize = 4;

/// A buffer object with its length cached (no Objective-C call per draw).
///
/// Its CPU-visible contents are authoritative (the index-range check, constant buffer
/// padding and buffer copies read them) unless the GPU has written it: UAV writes and
/// ordered blit uploads record their command buffer's serial in `gpu_write`, a native D3D12
/// group may use it up to the native side's horizon ([`Buf::follow_native`]), and a CPU reader
/// first waits until the later of the two completed (`Executor::cpu_current`).
pub struct Buf {
    pub buffer: Buffer,
    /// The D3D buffer's size: every write, copy, readback and view is bounded by it.
    pub len: u64,
    /// Bytes a shader may read from `buffer`: `len`, or more for a constant buffer grown
    /// for a shader that reads past its end (CB-PAD, [`cb_grow_on`]): the bytes from `len`
    /// to `cap` are zeros and stay zeros (nothing writes past `len`).
    pub cap: u64,
    /// D3D11_BUFFER_DESC.StructureByteStride (structured views).
    pub stride: u32,
    /// Serial of the executor's command buffer holding the last GPU write it recorded (0 =
    /// none; native groups are not recorded here, see [`Buf::follow_native`]).
    pub gpu_write: AtomicU64,
    /// Serial of the last GPU write that was a busy-GPU buffer copy ([`Buf::blit_writes`];
    /// statistics only).
    blit_write: AtomicU64,
    /// Views (texture buffers, UAVs) alias this MTLBuffer: it is never renamed, updates
    /// with GPU work pending are ordered blits instead.
    pub pinned: AtomicBool,
    /// UAV counters in this buffer still referenced by a view or a binding
    /// ([`CounterPin`]): pinned while non-zero.
    counter_pins: std::sync::atomic::AtomicU32,
    /// Bumped by every in-place write (CPU or GPU): derived copies (the realigned index
    /// twin) are stale when it moved.
    writes: AtomicU64,
    /// Producer memory (protocol 1.4 `BufferMemory`): the app writes it without telling
    /// the executor, so derived copies are never reused.
    pub external: bool,
    /// Per-block index bounds for indexed draws, each block valid for one contents version: a
    /// static index buffer is scanned once, not at every draw ([`index_bounds`]).
    bounds: std::sync::Mutex<IndexSummary>,
    /// Stream output: how much was written to it as a target (D3D's BufferFilledSize).
    pub so: std::sync::Mutex<SoFilled>,
    /// The placement heap it lives in (protocol 1.12): buffers placed there alias, so a
    /// write through any of them is one through all ([`PlacedHeap`]'s counters).
    pub heap: Option<Arc<PlacedHeap>>,
    /// Bound where the executor reads it on the CPU (index buffer of an indexed draw,
    /// constant buffer, restrided vertex buffer): updates never turn into GPU writes that
    /// such a read would wait for (`upload::plan_busy_update`).
    cpu_read: AtomicBool,
    /// Never grown ([`Buf::growable`]): the executor found no object id for it (a
    /// scratch buffer) or could not allocate the longer copy.
    no_grow: AtomicBool,
    /// The native D3D12 side's write horizon, once the buffer is in its registry:
    /// the serial of its last MTL4 group, which may read or write the buffer without the
    /// executor seeing it, so the buffer counts as GPU-written up to it ([`Buf::last_gpu_write`]).
    native: std::sync::OnceLock<Arc<AtomicU64>>,
    /// A D3D12 upload-heap buffer (`Ext::Va12` with `va12_flags::GPU_READ_ONLY`): the GPU never
    /// writes it, so a CPU read of it does not wait for the native horizon
    /// ([`Buf::last_gpu_write_for_read`]); CPU writes still do.
    gpu_read_only: AtomicBool,
    /// Protocol 1.41 `Ext::CbSlab`: a sub-allocated dynamic constant-buffer slab. Bindings into
    /// this buffer with non-zero `size` strictly bound readable bytes to `size` (reads past
    /// `offset + size` return zero); non-slab buffers keep pre-1.41 direct-bind behaviour.
    cb_slab: AtomicBool,
}

/// A placement heap of buffers or textures (protocol 1.12 `CreateHeap`). Its write counters
/// stand for every buffer placed in it: CPU readers of one wait for GPU writes through any
/// alias, and derived copies (index scans, repacked vertices) go stale with any write.
pub struct PlacedHeap {
    pub heap: vmmate_metal::Heap,
    pub textures: bool,
    writes: AtomicU64,
    gpu_write: AtomicU64,
    /// The stream's live heap budget this heap's bytes count against (released when the
    /// last resource placed in it goes).
    budget: Arc<HeapBudget>,
    bytes: u64,
}

impl PlacedHeap {
    /// A heap of `bytes` already reserved in `budget` ([`HeapBudget::reserve`]).
    pub fn new(
        heap: vmmate_metal::Heap,
        textures: bool,
        budget: Arc<HeapBudget>,
        bytes: u64,
    ) -> PlacedHeap {
        PlacedHeap {
            heap,
            textures,
            writes: AtomicU64::new(0),
            gpu_write: AtomicU64::new(0),
            budget,
            bytes,
        }
    }
}

impl Drop for PlacedHeap {
    fn drop(&mut self) {
        self.budget.release(self.bytes);
    }
}

/// Live placement heaps of one stream (count, bytes) against their caps: a hostile or
/// runaway stream cannot make the executor allocate heaps without bound. Heaps past a
/// cap get no Metal memory (their resources get their own storage, `exec::create_heap`).
pub struct HeapBudget {
    live: std::sync::Mutex<(u64, u64)>,
    max_heaps: u64,
    max_bytes: u64,
}

impl HeapBudget {
    pub fn new(max_heaps: u64, max_bytes: u64) -> HeapBudget {
        HeapBudget {
            live: std::sync::Mutex::new((0, 0)),
            max_heaps,
            max_bytes,
        }
    }

    /// Takes one heap of `bytes` if both caps allow it.
    pub fn reserve(&self, bytes: u64) -> bool {
        let mut l = self.live.lock().unwrap_or_else(|e| e.into_inner());
        let total = l.1.saturating_add(bytes);
        if l.0 >= self.max_heaps || total > self.max_bytes {
            return false;
        }
        *l = (l.0 + 1, total);
        true
    }

    pub fn release(&self, bytes: u64) {
        let mut l = self.live.lock().unwrap_or_else(|e| e.into_inner());
        *l = (l.0.saturating_sub(1), l.1.saturating_sub(bytes));
    }

    /// (live heaps, live bytes).
    pub fn live(&self) -> (u64, u64) {
        *self.live.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A stream-output target's filled size: known here (draws whose geometry shaders
/// output a fixed number of primitives place them on the CPU's count), or in a GPU
/// counter word that appending invocations advance (atomically; it may pass the end of
/// the buffer when the last ones did not fit).
pub struct SoFilled {
    pub bytes: Option<u32>,
    pub counter: Option<Buffer>,
}

impl Default for SoFilled {
    fn default() -> Self {
        SoFilled {
            bytes: Some(0),
            counter: None,
        }
    }
}

/// Indices per block of an [`IndexSummary`].
const SUMMARY_BLOCK: usize = 256;

/// Draws of fewer indices are scanned directly: cheaper than a lookup.
const SUMMARY_MIN: usize = 32;

/// Exact ranges an [`IndexSummary`] keeps per version before it starts over.
const SUMMARY_RANGES: usize = 4096;

/// Most summary blocks an [`IndexSummary`] keeps per buffer (4M indices, at most 384 KiB);
/// draws ending past it scan directly without growing `blocks`.
const SUMMARY_MAX_BLOCKS: usize = 1 << 14;

/// The indices of one buffer read as `size`-byte indices ([`index_bounds`]), per contents
/// version of the buffer:
/// - `ranges`: the answer for each (first index, count) drawn, so a mesh drawn again from an
///   unchanged buffer costs one lookup (engines draw the same ranges every frame);
/// - `blocks`: by blocks of [`SUMMARY_BLOCK`] from the buffer's start, each block's lowest and
///   highest index other than the cut value (all ones) and whether the cut value occurs, filled
///   by the first range of the version that covers the whole block, so a new range reads only
///   its partial blocks at either end.
///
/// Both belong to version `stamp - 1` (0: never filled), so a new version costs nothing until
/// the buffer is drawn from again.
#[derive(Default)]
struct IndexSummary {
    size: u32,
    blocks: Vec<SummaryBlock>,
    ranges_stamp: u64,
    ranges: std::collections::HashMap<
        u64,
        (IndexRange, bool),
        std::hash::BuildHasherDefault<crate::IdHasher>,
    >,
}

#[derive(Clone, Copy, Default)]
struct SummaryBlock {
    stamp: u64,
    range: IndexRange,
    cut: bool,
}

/// Lowest and highest index read (None: none).
type IndexRange = Option<(u32, u32)>;

impl Buf {
    pub fn new(buffer: Buffer, len: u64, stride: u32) -> Buf {
        Buf {
            buffer,
            len,
            cap: len,
            stride,
            gpu_write: AtomicU64::new(0),
            blit_write: AtomicU64::new(0),
            pinned: AtomicBool::new(false),
            counter_pins: std::sync::atomic::AtomicU32::new(0),
            writes: AtomicU64::new(0),
            external: false,
            bounds: Default::default(),
            so: Default::default(),
            heap: None,
            cpu_read: AtomicBool::new(false),
            no_grow: AtomicBool::new(false),
            native: std::sync::OnceLock::new(),
            gpu_read_only: AtomicBool::new(false),
            cb_slab: AtomicBool::new(false),
        }
    }

    /// A buffer of `len` bytes whose MTLBuffer holds zeros from `len` to `cap`
    /// ([`Buf::cap`]).
    pub fn new_grown(buffer: Buffer, len: u64, cap: u64, stride: u32) -> Buf {
        Buf {
            cap,
            ..Buf::new(buffer, len, stride)
        }
    }

    /// Whether the executor may replace it by a longer copy (CB-PAD): nothing aliases its
    /// MTLBuffer (views, a placement heap, producer memory) and it was not refused before.
    pub fn growable(&self) -> bool {
        !self.is_pinned()
            && !self.external
            && self.heap.is_none()
            && !self.no_grow.load(Ordering::Relaxed)
    }

    /// Never grow it ([`Buf::growable`]).
    pub fn refuse_grow(&self) {
        self.no_grow.store(true, Ordering::Relaxed);
    }

    /// The executor reads it on the CPU ([`Buf::cpu_read`]).
    pub fn mark_cpu_read(&self) {
        self.cpu_read.store(true, Ordering::Relaxed);
    }

    pub fn is_cpu_read(&self) -> bool {
        self.cpu_read.load(Ordering::Relaxed)
    }

    /// A buffer placed in `heap` (protocol 1.12): pinned (renaming would end the aliasing).
    pub fn new_placed(buffer: Buffer, len: u64, stride: u32, heap: Arc<PlacedHeap>) -> Buf {
        Buf {
            pinned: AtomicBool::new(true),
            heap: Some(heap),
            ..Buf::new(buffer, len, stride)
        }
    }

    /// A buffer over producer memory ([`Buf::external`]).
    pub fn new_external(buffer: Buffer, len: u64, stride: u32) -> Buf {
        Buf {
            external: true,
            ..Buf::new(buffer, len, stride)
        }
    }

    /// The contents changed in place.
    pub fn touch(&self) {
        self.writes.fetch_add(1, Ordering::Relaxed);
        if let Some(h) = &self.heap {
            h.writes.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Contents version: moves with every write to it (or, placed, to any alias).
    pub fn version(&self) -> u64 {
        let own = self.writes.load(Ordering::Relaxed);
        match &self.heap {
            Some(h) => own.wrapping_add(h.writes.load(Ordering::Relaxed)),
            None => own,
        }
    }

    pub fn is_pinned(&self) -> bool {
        self.pinned.load(Ordering::Relaxed) || self.counter_pins.load(Ordering::Relaxed) != 0
    }

    pub fn pin(&self) {
        self.pinned.store(true, Ordering::Relaxed);
    }

    /// The GPU writes this buffer in the command buffer that will signal `serial`.
    pub fn gpu_writes(&self, serial: u64) {
        self.gpu_write.fetch_max(serial, Ordering::Relaxed);
        if let Some(h) = &self.heap {
            h.gpu_write.fetch_max(serial, Ordering::Relaxed);
        }
        self.touch();
    }

    /// [`Buf::gpu_writes`] by a buffer copy the executor ran as a blit because the GPU was
    /// busy (`transfer.rs` copy_buffer): a draw that then reads it on the CPU counts its sync as
    /// `exec_sync_draw_copy` (audit F5).
    pub fn blit_writes(&self, serial: u64) {
        self.gpu_writes(serial);
        self.blit_write.fetch_max(serial, Ordering::Relaxed);
    }

    /// Whether the last GPU write to it ([`Buf::last_gpu_write`]) was a [`Buf::blit_writes`].
    pub fn last_write_was_blit(&self) -> bool {
        let b = self.blit_write.load(Ordering::Relaxed);
        b != 0 && b == self.classic_write()
    }

    /// Serial of the last GPU write the executor recorded for it (or, placed, for any alias).
    fn classic_write(&self) -> u64 {
        let own = self.gpu_write.load(Ordering::Relaxed);
        match &self.heap {
            Some(h) => own.max(h.gpu_write.load(Ordering::Relaxed)),
            None => own,
        }
    }

    /// Serial up to which the GPU may write it (or, placed, any alias): the executor's own
    /// writes and, in the native registry, the native side's horizon ([`Buf::follow_native`]).
    /// CPU writes and moves wait for or order after it.
    pub fn last_gpu_write(&self) -> u64 {
        let own = self.classic_write();
        match self.native.get() {
            Some(n) => own.max(n.load(Ordering::Relaxed)),
            None => own,
        }
    }

    /// [`Buf::last_gpu_write`] for a CPU read: without the native horizon when the GPU cannot
    /// write it ([`Buf::set_gpu_read_only`], a D3D12 upload heap).
    pub fn last_gpu_write_for_read(&self) -> u64 {
        if self.gpu_read_only.load(Ordering::Relaxed) {
            self.classic_write()
        } else {
            self.last_gpu_write()
        }
    }

    /// The producer says the GPU never writes it (`va12_flags::GPU_READ_ONLY`).
    pub fn set_gpu_read_only(&self) {
        self.gpu_read_only.store(true, Ordering::Relaxed);
    }

    /// [`Buf::set_gpu_read_only`] was called (a move hands it to the new storage).
    pub fn is_gpu_read_only(&self) -> bool {
        self.gpu_read_only.load(Ordering::Relaxed)
    }

    /// Marks this buffer as a protocol 1.41 dynamic constant-buffer slab (`Ext::CbSlab`).
    pub fn set_cb_slab(&self) {
        self.cb_slab.store(true, Ordering::Relaxed);
    }

    /// [`Buf::set_cb_slab`] was called (preserved across buffer moves).
    pub fn is_cb_slab(&self) -> bool {
        self.cb_slab.load(Ordering::Relaxed)
    }

    /// The buffer entered the native side's registry: its last GPU write is at least
    /// `horizon` from now on (the first horizon stays; there is one native side).
    pub fn follow_native(&self, horizon: &Arc<AtomicU64>) {
        self.native.get_or_init(|| horizon.clone());
    }
}

/// A bound unordered access view, resolved for both ways a shader can declare its slot.
#[derive(Clone)]
pub struct UavBind {
    /// Raw / structured access (`device uint *`): the buffer, byte offset and byte size
    /// of the view (buffer views only).
    pub words: Option<(Arc<Buf>, u64, u64)>,
    /// Typed access (a read-write texture): a texture view, or a texture buffer over a
    /// buffer view.
    pub texture: Option<Arc<Texture>>,
    /// The texture `texture` is a view of (None: not a view): declared with it to the
    /// fragment stage (`useResources`, see `Bindings::prepare`).
    pub parent: Option<Arc<Texture>>,
    /// The append / consume counter in app memory (protocol 1.18 `Ext::UavCounter`).
    pub counter: Option<Arc<CounterPin>>,
}

/// A UAV counter word in app memory (protocol 1.18 `Ext::UavCounter`): its buffer and byte
/// offset. The buffer stays pinned (shaders write it through this binding, so it must not
/// be renamed) while a view or a binding holds one of these: re-attaching or destroying
/// the view drops the view's reference, the last binding's goes with the binding.
pub struct CounterPin {
    pub buf: Arc<Buf>,
    pub offset: u64,
}

impl CounterPin {
    pub fn new(buf: Arc<Buf>, offset: u64) -> Arc<CounterPin> {
        buf.counter_pins.fetch_add(1, Ordering::Relaxed);
        Arc::new(CounterPin { buf, offset })
    }
}

impl Drop for CounterPin {
    fn drop(&mut self) {
        self.buf.counter_pins.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Byte offset in the executor's dummy buffer of the scratch words bound for counters the
/// shader updates but the view does not have: one word per UAV counter slot (u0-u7), so two
/// unattached counters of one dispatch never share a word. The dummy's first
/// `COUNTER_SCRATCH` bytes stay zero for the slots that read it; nothing writes below.
/// The words are never reset: an unattached counter's value is undefined in D3D12 (its
/// debug layer refuses such a view), and every raw / structured UAV store is bounds-checked
/// against the view's size (`vmm_uav_sizes`), so a grown or wrapped index writes nothing.
pub const COUNTER_SCRATCH: usize = 128;
/// The scratch word of unattached UAV counter slot `n` (< 8).
pub const fn counter_scratch(n: u8) -> usize {
    COUNTER_SCRATCH + 4 * (n as usize & 7)
}
/// Byte offset of the scratch words bound as the counters of stream-output targets that
/// have none (one per target slot), above the UAV counters' words.
pub const SO_COUNTER_SCRATCH: usize = COUNTER_SCRATCH + 32;
/// The dummy buffer's size: zeros below `COUNTER_SCRATCH`, the scratch counter words above.
pub const DUMMY_BYTES: usize = 256;
const _: () = assert!(SO_COUNTER_SCRATCH + 16 <= DUMMY_BYTES);

/// A typed UAV bound as a view of another type that a Metal view of the declared type can
/// stand for (D3D hardware reads it as the declared type): a one-slice 2D array as a 2D
/// texture (Godot binds its UAVs that way), a 2D texture as a 2D array.
pub(crate) fn uav_adaptable(t: &Texture, ty: TextureType) -> bool {
    use TextureType::*;
    matches!(
        (t.texture_type(), ty),
        (D2Array, D2) if t.slices() == 1
    ) || matches!((t.texture_type(), ty), (D2, D2Array))
}

/// What a shader declares at one UAV slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UavSlotKind {
    /// RWByteAddressBuffer / RWStructuredBuffer: `device uint *` + size entry.
    Words,
    /// RWBuffer / RWTexture*: a read-write texture of this type and element class.
    Typed(vmmate_metal::TextureType, vmmate_dxbc::msl::ComponentType),
}

/// Checks a shader's UAV slots against `uavs` (unbound raw/structured slots are fine:
/// they get a zero-size buffer, so every access is dropped as D3D defines).
pub fn check_uavs(
    op: u16,
    sh: &Shader,
    uavs: &[Option<UavBind>; UAV_SLOTS],
) -> Result<(), ExecError> {
    for &(n, kind) in &sh.uavs {
        let bound = uavs[n as usize].as_ref();
        match kind {
            UavSlotKind::Words => {
                if bound.is_some_and(|u| u.words.is_none()) {
                    return Err(ExecError::BadValue {
                        op,
                        what: "raw/structured UAV slot bound to a texture view",
                    });
                }
            }
            UavSlotKind::Typed(ty, comp) => {
                let texture = bound.and_then(|u| u.texture.as_ref());
                if texture.is_none() && sh.optional_uavs & (1 << n) != 0 {
                    continue;
                }
                let t = texture.ok_or(ExecError::Unbound {
                    op,
                    what: "typed UAV",
                    slot: u32::from(n),
                })?;
                if t.texture_type() != ty && !uav_adaptable(t, ty) {
                    // the first few, for diagnosis (which view types an app binds)
                    {
                        use std::sync::atomic::{AtomicU32, Ordering};
                        static SEEN: AtomicU32 = AtomicU32::new(0);
                        if SEEN.fetch_add(1, Ordering::Relaxed) < 8 {
                            eprintln!(
                                "vmmate-gpu: u{n}: shader declares {ty:?}, bound {:?} {:?} ({} slices)",
                                t.texture_type(),
                                t.format(),
                                t.slices()
                            );
                        }
                    }
                    return Err(ExecError::BadValue {
                        op,
                        what: "UAV type differs from the shader's",
                    });
                }
                if crate::formats::component_class(t.format()) != comp {
                    return Err(ExecError::BadValue {
                        op,
                        what: "UAV format class differs from the shader's",
                    });
                }
            }
        }
    }
    Ok(())
}

/// The UAV byte-size array the translated shader reads at `UAV_SIZES_SLOT` (0 for
/// unbound and typed slots).
pub fn uav_sizes(uavs: &[Option<UavBind>; UAV_SLOTS]) -> [u8; RAW_UAV_SLOTS * 4] {
    let mut out = [0u8; RAW_UAV_SLOTS * 4];
    for (i, u) in uavs[..RAW_UAV_SLOTS].iter().enumerate() {
        if let Some((_, _, size)) = u.as_ref().and_then(|u| u.words.as_ref()) {
            let s = (*size).min(u64::from(!3u32)) as u32;
            out[i * 4..i * 4 + 4].copy_from_slice(&s.to_le_bytes());
        }
    }
    out
}

/// [`uav_sizes`] with a shader's SRV buffers (`Shader::srv_buffers`) at their slots: the bytes
/// of the buffer view bound at each one's SRV slot (0 when nothing is bound or the bound view is
/// not a buffer view: the shader then reads 0).
pub fn buffer_sizes(
    uavs: &[Option<UavBind>; UAV_SLOTS],
    srv_buffers: &[(u8, u8)],
    srvs: &[Option<Arc<Texture>>],
) -> [u8; RAW_UAV_SLOTS * 4] {
    let mut out = uav_sizes(uavs);
    for &(n, slot) in srv_buffers {
        let s = srv_buffer(srvs, n).map_or(0, |(_, _, len)| {
            len.min(!3usize as u32 as usize) as u32 & !3
        });
        let i = slot as usize * 4;
        if let Some(o) = out.get_mut(i..i + 4) {
            o.copy_from_slice(&s.to_le_bytes());
        }
    }
    out
}

/// The buffer view bound at SRV slot `n`: (buffer, byte offset, byte length).
pub fn srv_buffer(srvs: &[Option<Arc<Texture>>], n: u8) -> Option<(&Buffer, usize, usize)> {
    srvs.get(n as usize)?.as_ref()?.buffer_source()
}

/// CB-PAD `VMMATE_GPU_CB_GROW` (default on, `0` off): a constant buffer bound shorter than
/// a shader reads is sent as a padded copy once and then grown ([`want_grow`]), so later
/// binds use the buffer itself instead of a new padded copy each time.
pub(crate) fn cb_grow_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        crate::allon::on_value(vmmate_brand::var("VMMATE_GPU_CB_GROW").ok().as_deref())
    })
}

/// Most zero bytes a grow adds past a buffer's end (a D3D11 constant buffer is at most
/// 64 KiB): a shader declaring more keeps the padded copy.
pub const CB_GROW_MAX_TAIL: u64 = 64 << 10;

/// Whether a buffer of `len` bytes may grow: D3D11-sized constant buffers only. A big
/// buffer bound as constants at an offset (a constant ring) would leave the pool's size
/// classes or double its class, and every later rename would pay for that.
pub fn cb_growable_len(len: u64) -> bool {
    len <= CB_GROW_MAX_TAIL
}

/// The size a buffer of `len` bytes grows to for a shader reading `need` bytes at `off`
/// (rounded up to 256 bytes), or None when it reads nothing past `len` or would add more
/// than [`CB_GROW_MAX_TAIL`].
pub fn cb_grow_cap(len: u64, off: u64, need: u64) -> Option<u64> {
    let cap = off.checked_add(need)?.checked_next_multiple_of(256)?;
    (off.checked_add(need)? > len && cap - len <= CB_GROW_MAX_TAIL).then_some(cap)
}

/// A padded send of `b` (bound at `off` for a shader reading `need` bytes): queues it in
/// `grow` for the executor to grow before its next command (`Executor::grow_cbs`), one
/// entry per buffer with the largest size asked for.
pub(crate) fn want_grow(grow: &mut Vec<(Arc<Buf>, u64)>, b: &Arc<Buf>, off: u32, need: usize) {
    if !cb_grow_on() || !cb_growable_len(b.len) || !b.growable() {
        return;
    }
    let Some(cap) = cb_grow_cap(b.len, u64::from(off), need as u64) else {
        return;
    };
    match grow.iter_mut().find(|(x, _)| Arc::ptr_eq(x, b)) {
        Some(g) => g.1 = g.1.max(cap),
        None => grow.push((b.clone(), cap)),
    }
}

/// Readable `(cap, data_len)` bytes from `off` in `b` for a constant-buffer binding with
/// protocol `size` (0 = full buffer from `off`).
///
/// Only buffers registered as a protocol 1.41 dynamic CB slab (`Ext::CbSlab`) treat a
/// non-zero `size < b.len - off` as a strict readable upper bound (reads past `size` return
/// zeros, never neighbouring slab slices). Non-slab buffers keep the pre-1.41 direct-bind
/// behaviour (`b.cap - off`, `b.len - off`) unchanged.
pub(crate) fn cb_bounds(b: &Buf, off: u32, size: u32) -> (u64, u64) {
    let avail = b.len.saturating_sub(u64::from(off));
    if b.is_cb_slab() && size > 0 && u64::from(size) < avail {
        let s = u64::from(size);
        (s, s)
    } else {
        (b.cap.saturating_sub(u64::from(off)), avail)
    }
}

pub enum Cb {
    None,
    /// Buffer bound at a byte offset with optional readable byte size (0 = full buffer from offset).
    Buffer(Arc<Buf>, u32, u32),
    /// Inline bytes (SetConstantBytes) held in `Bindings::cb_bytes`.
    Bytes,
}

/// A resolved SetState.
pub struct State {
    pub vs: Arc<Shader>,
    pub ps: Option<Arc<Shader>>,
    /// D3D11_PRIMITIVE_TOPOLOGY (geometry shader draws need list / strip / adjacency).
    pub topology: u32,
    pub layout: Option<Arc<InputLayout>>,
    pub blend: crate::pipeline::BlendState,
    /// Resolved rasterizer state (id 0 = D3D11 default).
    pub raster: crate::formats::Raster,
    /// Resolved depth/stencil state (id 0 = D3D11 default).
    pub depth_stencil: Arc<DepthStencilState>,
    pub primitive: Primitive,
    /// D3D11 SampleMask (OMSetBlendState).
    pub sample_mask: u32,
}

pub struct VertexBinding {
    pub buffer: Arc<Buf>,
    pub stride: u32,
    pub offset: u32,
    /// Bytes the slot may read from `offset` (a D3D12 view's SizeInBytes,
    /// `Ext::VertexBufferSizes`); `u32::MAX`: up to the buffer's end.
    pub size: u32,
}

impl VertexBinding {
    /// The byte the slot's reads end at: the buffer's end or the view's, whichever comes first.
    /// A draw reading past it reads 0 there (`Bindings::prepare`).
    pub fn end(&self) -> u64 {
        self.buffer
            .len
            .min(u64::from(self.offset) + u64::from(self.size))
    }
}

/// Whether a vertex stride is one Metal cannot fetch with (`attributeStride` must be a
/// multiple of 4; D3D allows any). Such buffers are repacked ([`Restride`]); stride 0 is
/// not (D3D9's own path makes it per-instance data).
pub fn needs_restride(stride: u32) -> bool {
    !stride.is_multiple_of(4) || stride == 0
}

/// A vertex buffer slot's repacked copy: vertices `stride` bytes apart in the app's buffer
/// copied `stride` rounded up to 4 apart, for one (buffer, contents version, offset, stride,
/// vertex count). The buffer is held weakly: while the copy lives its `Buf` allocation is
/// not freed, so a renamed buffer (a fresh `Buf`, version 0 again) can never reuse its
/// address and pass for the old one.
pub struct Restride {
    src: std::sync::Weak<Buf>,
    key: RestrideKey,
    /// Vertices in the copy: the draw's count, or for stride 0 a power of two at least the
    /// largest count drawn (every vertex is the same element, so a larger copy serves any
    /// smaller draw).
    count: u64,
    pub buffer: Buffer,
    pub stride: u32,
    /// Byte offset the slot is bound at: 0 for a per-draw copy, the first vertex of the binding
    /// in an [`Arena`] copy.
    pub offset: u64,
    /// A zero-padded copy (a draw past the buffer's end): the elements (offset, size) [`robust_cut`]
    /// cut, part of what it holds; empty for every other copy.
    cut: Vec<(u32, u32)>,
    /// [`VertexBinding::end`] when a per-draw copy was made (bytes past it are zero in the
    /// copy); 0 for an arena copy.
    end: u64,
}

/// Largest stride-0 repacked vertex copy (those are not bounded by their buffer's size; a
/// copy of another stride is at most the buffer's bytes).
const MAX_RESTRIDE_BYTES: u64 = 64 << 20;

/// (contents version, stride, offset, vertex count (0 for stride 0), bytes copied per vertex).
type RestrideKey = (u64, u32, u32, u64, u32);

/// The key of a copy for a draw of `count` vertices and the vertices to build when a new
/// copy is needed, or None when a stride-0 copy would pass [`MAX_RESTRIDE_BYTES`]. Stride 0
/// is keyed on the element alone (count 0), sized to a power of two at least `count`
/// (at least `have`, the copy it replaces), so draws of varying counts reuse one copy.
fn restride_plan(
    version: u64,
    stride: u32,
    offset: u32,
    count: u64,
    width: u32,
    have: u64,
) -> Option<(RestrideKey, u64)> {
    if stride != 0 {
        return Some(((version, stride, offset, count, width), count));
    }
    let s4 = u64::from(width.next_multiple_of(4).max(4));
    let max = MAX_RESTRIDE_BYTES / s4;
    if count > max {
        return None;
    }
    let build = count.max(have).max(1).next_power_of_two().min(max);
    Some(((version, 0, offset, 0, width), build))
}

/// Whether a copy with `key` holds the stride-0 element a draw reads at (`stride`,
/// `offset`, `width`) (then its capacity carries over to the rebuilt copy).
fn same_stride0_element(key: RestrideKey, stride: u32, offset: u32, width: u32) -> bool {
    key.1 == 0 && stride == 0 && key.2 == offset && key.4 == width
}

/// Whether a repacked copy made from `src` with `key` (holding `have` vertices) still serves
/// a draw of `count` vertices from `buf` with key `now`: the same `Buf` (its allocation is
/// kept by the `Weak`, so the address is not reused), the same key (contents version,
/// stride, offset, count, width) and enough vertices.
fn restride_fresh(
    src: &std::sync::Weak<Buf>,
    key: RestrideKey,
    have: u64,
    buf: &Arc<Buf>,
    now: RestrideKey,
    count: u64,
) -> bool {
    std::ptr::eq(src.as_ptr(), Arc::as_ptr(buf)) && key == now && have >= count
}

/// `count` vertices of `width` bytes, `stride` apart in `src` (from `offset`), laid out
/// `width` rounded up to 4 apart. `width` is the stride, or for stride 0 (D3D: every vertex
/// reads the same element; Metal takes no stride 0) the bytes the draw fetches per vertex.
/// The last vertex may be short (its fetched elements end before the stride: the bounds
/// check covers what is read, not whole strides).
pub fn restride(src: &[u8], offset: usize, stride: usize, count: usize, width: usize) -> Vec<u8> {
    let s4 = width.next_multiple_of(4).max(4);
    let mut out = vec![0u8; (count * s4).max(4)];
    for v in 0..count {
        let from = offset + v * stride;
        if from >= src.len() {
            break;
        }
        let n = width.min(src.len() - from);
        out[v * s4..v * s4 + n].copy_from_slice(&src[from..from + n]);
    }
    out
}

/// D3D11 robust vertex fetch ([`robust_vertex_switch`]; D3D11.3 functional spec 8.19.2, "Any
/// calculated address that would fall out of bounds for a Buffer ... the return is 0 in all
/// non-missing components of the format"): in `out`, a [`restride`] copy of vertices `stride`
/// apart from `offset` in a buffer of `len` bytes, laid out `stride4` apart, zeroes every
/// element (`spans`: offset and size within a vertex) that does not lie wholly inside the buffer.
/// `restride` keeps the leading bytes of a vertex the buffer ends inside and leaves the vertices
/// past it zero; an element the end cuts reads 0 whole, as the geometry path's pulled fetch does.
pub fn robust_cut(
    out: &mut [u8],
    len: usize,
    (offset, stride, stride4): (usize, usize, usize),
    spans: &[(u32, u32)],
) {
    let reach = spans
        .iter()
        .map(|&(o, n)| o as usize + n as usize)
        .max()
        .unwrap_or(0);
    // vertices before `first` hold every element whole (stride 0: one element, every vertex)
    let first = match (stride, len.checked_sub(offset + reach)) {
        (_, None) => 0,
        (0, Some(_)) => return,
        (_, Some(room)) => room / stride + 1,
    };
    for v in first..out.len() / stride4 {
        let from = offset + v * stride;
        if stride != 0 && from >= len {
            break;
        }
        for &(o, n) in spans {
            let (o, n) = (o as usize, n as usize);
            if from + o + n <= len {
                continue;
            }
            let at = (v * stride4 + o).min(out.len());
            let to = (at + n).min(out.len());
            out[at..to].fill(0);
        }
    }
}

/// Restride arenas an executor keeps, most recently used first ([`Arena`]); a new key past
/// them evicts the least recently used (counted: [`RestrideCounts::evictions`]).
const ARENAS: usize = 16;

/// Largest arena; a draw whose vertex window needs more takes the per-draw copy.
const ARENA_MAX_BYTES: u64 = 64 << 20;

/// Most bytes the arenas keep together: a new arena past it evicts the least recently used
/// ones (counted: [`RestrideCounts::cap_evictions`]).
const ARENA_TOTAL_BYTES: u64 = 256 << 20;

/// Producer-memory ranges in flight an arena tracks ([`Arena::busy`]); one more merges them all
/// into their hull.
const BUSY_SPANS: usize = 8;

/// An inclusive range of source vertices.
type Span = (u64, u64);

/// The source an arena repacks: (buffer address, stride, binding offset modulo the stride).
/// The address is unique while the arena lives (it holds the [`Buf`] weakly).
type ArenaKey = (usize, u32, u32);

/// What an arena holds, without its Metal buffer (so [`arena_plan`] is a pure function).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ArenaMeta {
    key: ArenaKey,
    /// Contents version the copied vertices hold (not trusted for producer memory).
    version: u64,
    /// The source vertex at the arena's first element: source vertex `x` is at
    /// `(x - from) * stride4`.
    from: u64,
    /// Vertices the arena has room for.
    cap: u64,
}

/// FC1 Part 2 (`VMMATE_RESTRIDE_ARENA`, default on, docs/designs/exec-frame-cost.md): one repacked copy
/// per (buffer, stride, binding offset modulo the stride), laid out like the source from vertex
/// `from` on (at most the binding's first vertex). A draw copies only the vertices it reads that
/// the copy lacks for the buffer's contents version (producer memory: the vertices it reads, at
/// every draw) and binds the copy at the binding's first vertex. The per-draw path instead makes a
/// fresh MTLBuffer of every vertex from the binding offset up to the last one the draw reads.
struct Arena {
    meta: ArenaMeta,
    /// Held weakly, as [`Restride::src`]: the address cannot be reused while the arena lives,
    /// and an arena whose source is gone is dropped at the next miss.
    src: std::sync::Weak<Buf>,
    buffer: Buffer,
    /// Source vertices copied for `meta.version` (one interval).
    filled: Option<Span>,
    /// Producer memory: the vertices draws not yet completed read, each span with the serial
    /// of the newest draw that read it ([`busy_add`]); a draw that would rewrite one of them
    /// with other bytes gets a fresh arena (copy on conflict).
    busy: Vec<(Span, u64)>,
}

impl ArenaMeta {
    /// Bytes of its Metal buffer.
    fn bytes(&self) -> u64 {
        self.cap * u64::from(self.key.1.next_multiple_of(4))
    }
}

impl AsRef<ArenaMeta> for ArenaMeta {
    fn as_ref(&self) -> &ArenaMeta {
        self
    }
}

impl AsRef<ArenaMeta> for Arena {
    fn as_ref(&self) -> &ArenaMeta {
        &self.meta
    }
}

/// What the vertex repacks cost (FC1 Part 2; both paths count, so an A/B reads one counter).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RestrideCounts {
    /// Copies made (a per-draw copy, or a range copied into an arena).
    pub copies: u64,
    /// Bytes those copies wrote.
    pub bytes: u64,
    /// Arena draws that copied nothing (the arena held the vertices for this version).
    pub hits: u64,
    /// Arena MTLBuffers made (a total: the kick line prints its rate per interval and the total,
    /// since an executor makes most of them before the first frames it measures).
    pub arenas: u64,
    /// Arenas dropped for a new key with [`ARENAS`] kept (each miss after it makes a new one),
    /// or past [`ARENA_TOTAL_BYTES`].
    pub evictions: u64,
    /// The evictions [`ARENA_TOTAL_BYTES`] forced (part of `evictions`).
    pub cap_evictions: u64,
    /// Arenas dropped at a miss because their source buffer was gone.
    pub dropped: u64,
    /// Producer-memory draws that would have rewritten, with other bytes, vertices a draw in
    /// flight reads from the arena (an app rewriting what it drew without DISCARD): each got a
    /// fresh arena (counted in `arenas` too).
    pub conflicts: u64,
    /// Per-draw copies (the old path, counted in `copies` too) by why the arena did not serve
    /// them: the switch off (`VMMATE_RESTRIDE_ARENA=0`), stride 0, a draw with no vertex
    /// range, a window past [`ARENA_MAX_BYTES`].
    pub per_draw_off: u64,
    pub per_draw_stride0: u64,
    pub per_draw_no_range: u64,
    pub per_draw_window: u64,
    /// Per-draw copies made for draws that read past a vertex buffer's end (zero-padded:
    /// [`robust_vertex_switch`]), counted in `copies` too and in none of the `per_draw_*`.
    pub oob: u64,
    /// Arenas kept now, at most [`ARENAS`] (not a total: [`Bindings::restride_stats`] reads it).
    pub live: u64,
    /// Bytes of the arenas kept now (not a total).
    pub live_bytes: u64,
}

/// `VMMATE_RESTRIDE_ARENA` (default on since the FC1 flip): `0` keeps the per-draw copy (the kill
/// switch), any other value or none draws from arenas.
pub fn restride_arena_switch(v: Option<&str>) -> bool {
    v != Some("0")
}

/// `VMMATE_ROBUST_VERTEX` (default on): a draw that reads past a vertex buffer's end is drawn
/// from a zero-padded copy (D3D11's zero reads, [`robust_cut`]); `0` refuses it with
/// `ExecError::OutOfRange` as before (the kill switch).
pub fn robust_vertex_switch(v: Option<&str>) -> bool {
    v != Some("0")
}

/// Where an arena draw's vertices go ([`arena_plan`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArenaPlan {
    /// Arena `at` holds the window; bind it at byte offset `bind`.
    Hit { at: usize, bind: u64 },
    /// A new arena of `cap` vertices from source vertex `from`, bound at `bind`. It replaces
    /// arena `replace` (the same key: another contents version, or a window that does not fit),
    /// and the `evict` least recently used others go: one for a new key with [`ARENAS`] kept,
    /// and as many as keep the total within [`ARENA_TOTAL_BYTES`] (`over_bytes` of them).
    New {
        from: u64,
        cap: u64,
        replace: Option<usize>,
        evict: usize,
        over_bytes: usize,
        bind: u64,
    },
    /// The window passes [`ARENA_MAX_BYTES`]: the per-draw copy serves the draw.
    Fallback,
}

/// The arena for a draw whose binding starts at source vertex `k` and reads source vertices up to
/// `hi` (`k <= hi < avail`, the vertices the source has from the binding's offset class), with
/// `stride4`-byte elements. An arena serves it when it has the key, the contents version (any,
/// for producer memory) and the window `[from, from + cap)` covering `k..=hi` (the binding's
/// first vertex must be inside: Metal takes no negative offset). A new arena starts at `k`, or at
/// the replaced one's start when that is lower and its version still holds (two bindings of one
/// buffer then share it); it is sized to the next power of two of the window, clamped to the
/// source and to [`ARENA_MAX_BYTES`]; a regrown window that would pass it starts at `k` instead, so
/// only a draw whose own window passes it falls back. The least recently used arenas past [`ARENAS`] or
/// [`ARENA_TOTAL_BYTES`] go.
fn arena_plan<A: AsRef<ArenaMeta>>(
    arenas: &[A],
    key: ArenaKey,
    version: u64,
    external: bool,
    (k, hi): (u64, u64),
    avail: u64,
    stride4: u64,
) -> ArenaPlan {
    let found = arenas.iter().position(|a| a.as_ref().key == key);
    let current = found
        .map(|i| *arenas[i].as_ref())
        .filter(|a| external || a.version == version);
    if let (Some(at), Some(a)) = (found, current)
        && a.from <= k
        && hi < a.from + a.cap
    {
        return ArenaPlan::Hit {
            at,
            bind: (k - a.from) * stride4,
        };
    }
    let max = ARENA_MAX_BYTES / stride4;
    // regrown from the old start while that fits the limit, else from the binding's first vertex
    let from = current
        .map(|a| a.from.min(k))
        .filter(|&f| hi + 1 - f <= max)
        .unwrap_or(k);
    let need = hi + 1 - from;
    if need > max {
        return ArenaPlan::Fallback;
    }
    let cap = need
        .next_power_of_two()
        .min(avail.saturating_sub(from))
        .min(max)
        .max(need);
    let others = || {
        arenas
            .iter()
            .enumerate()
            .filter(move |&(i, _)| Some(i) != found)
            .map(|(_, a)| a.as_ref())
    };
    let kept = arenas.len() - usize::from(found.is_some());
    let mut total = cap * stride4 + others().map(ArenaMeta::bytes).sum::<u64>();
    let (mut evict, mut over_bytes) = (0, 0);
    for a in others().rev() {
        let by_count = kept - evict >= ARENAS;
        if !by_count && total <= ARENA_TOTAL_BYTES {
            break;
        }
        over_bytes += usize::from(!by_count);
        total -= a.bytes();
        evict += 1;
    }
    ArenaPlan::New {
        from,
        cap,
        replace: found,
        evict,
        over_bytes,
        bind: (k - from) * stride4,
    }
}

/// The first element a per-instance slot fetches: `start_instance / rate`. D3D reads
/// `start_instance + i / rate` for instance `i`; Metal does not document whether stage-in with a
/// step rate reads that or `(base_instance + i) / rate`. The second is lower, so a copy from here
/// to `start_instance + (count - 1) / rate` (the last element either way) serves both.
fn instance_first(start_instance: u32, rate: u32) -> u64 {
    u64::from(start_instance) / u64::from(rate.max(1))
}

/// The source vertex ranges a draw reading `lo..=hi` copies into an arena holding `filled`,
/// and what the arena holds after. A copy is trusted for one contents version, never for
/// producer memory (`external`: the app writes it without telling the executor).
fn arena_fill(
    filled: Option<Span>,
    lo: u64,
    hi: u64,
    external: bool,
) -> ([Option<Span>; 2], Option<Span>) {
    match filled {
        _ if external => ([Some((lo, hi)), None], None),
        None => ([Some((lo, hi)), None], Some((lo, hi))),
        Some((a, b)) if a <= lo && hi <= b => ([None, None], filled),
        Some((a, b)) => {
            let (lo, hi) = (lo.min(a), hi.max(b));
            (
                [(lo < a).then(|| (lo, a - 1)), (hi > b).then(|| (b + 1, hi))],
                Some((lo, hi)),
            )
        }
    }
}

/// Source vertices from `from` on (`stride` bytes each, `stride` apart from `base` in `src`)
/// into `dst`, `stride4` apart: as many as `dst` holds. A vertex past the end of `src` is
/// left as it is; a short last one gets the bytes `src` has.
fn restride_range(
    src: &[u8],
    base: usize,
    stride: usize,
    stride4: usize,
    from: usize,
    dst: &mut [u8],
) {
    for (i, out) in dst.chunks_exact_mut(stride4).enumerate() {
        let at = base + (from + i) * stride;
        if at >= src.len() {
            break;
        }
        let n = stride.min(src.len() - at);
        out[..n].copy_from_slice(&src[at..at + n]);
    }
}

/// Whether `lo..=hi` overlaps a span of `busy` ([`Arena::busy`]).
fn busy_overlaps(busy: &[(Span, u64)], (lo, hi): Span) -> bool {
    busy.iter().any(|&((a, b), _)| a <= hi && lo <= b)
}

/// Records that a draw encoded at `serial` reads `lo..=hi`: spans it overlaps or touches merge
/// with it (the newest serial kept); past [`BUSY_SPANS`] every span merges into the hull.
fn busy_add(busy: &mut Vec<(Span, u64)>, (mut lo, mut hi): Span, mut serial: u64) {
    busy.retain(|&((a, b), s)| {
        let touches = a <= hi.saturating_add(1) && lo <= b.saturating_add(1);
        if touches {
            (lo, hi, serial) = (lo.min(a), hi.max(b), serial.max(s));
        }
        !touches
    });
    busy.push(((lo, hi), serial));
    if busy.len() > BUSY_SPANS {
        let hull = busy.iter().fold(busy[0], |((lo, hi), s), &((a, b), t)| {
            ((lo.min(a), hi.max(b)), s.max(t))
        });
        busy.clear();
        busy.push(hull);
    }
}

/// [`restride_range`] into producer memory's arena while draws in flight read `busy`: only the
/// vertices whose bytes differ from the arena's are written, and a differing vertex inside a
/// busy span stops it (None: the caller copies into a fresh arena). Some(bytes written).
fn restride_unless_busy(
    src: &[u8],
    (base, stride, stride4): (usize, usize, usize),
    from: usize,
    dst: &mut [u8],
    busy: &[(Span, u64)],
) -> Option<u64> {
    let mut wrote = 0;
    for (i, out) in dst.chunks_exact_mut(stride4).enumerate() {
        let at = base + (from + i) * stride;
        if at >= src.len() {
            break;
        }
        let n = stride.min(src.len() - at);
        let (new, old) = (&src[at..at + n], &mut out[..n]);
        if new == old {
            continue;
        }
        let v = (from + i) as u64;
        if busy.iter().any(|&((a, b), _)| a <= v && v <= b) {
            return None;
        }
        old.copy_from_slice(new);
        wrote += n as u64;
    }
    Some(wrote)
}

/// The arena copy for a draw reading elements `first..=last` (counted from the binding offset)
/// of `vb` (a stride that is not a multiple of 4, not 0): (copy, byte offset to bind it at,
/// its stride). None: the window would pass [`ARENA_MAX_BYTES`] (the per-draw copy serves it).
fn arena_restride(
    arenas: &mut Vec<Arena>,
    counts: &mut RestrideCounts,
    dev: &Device,
    vb: &VertexBinding,
    (first, last): (u64, u64),
    (serial, completed): (u64, u64),
) -> Result<Option<(Buffer, u64, u32)>, String> {
    let stride = vb.stride;
    let (s, s4) = (u64::from(stride), u64::from(stride.next_multiple_of(4)));
    let base = vb.offset % stride;
    let k = u64::from(vb.offset / stride);
    let (lo, hi) = (k + first, k + last);
    let buf = &vb.buffer;
    let version = buf.version();
    let key = (Arc::as_ptr(buf) as usize, stride, base);
    let avail = buf.len.saturating_sub(u64::from(base)).div_ceil(s);
    let plan =
        |arenas: &[Arena]| arena_plan(arenas, key, version, buf.external, (k, hi), avail, s4);
    let mut p = plan(arenas);
    if matches!(p, ArenaPlan::New { .. }) {
        // a miss: arenas of buffers the app destroyed or renamed go first
        let before = arenas.len();
        arenas.retain(|a| a.src.strong_count() > 0);
        if arenas.len() < before {
            counts.dropped += (before - arenas.len()) as u64;
            p = plan(arenas);
        }
    }
    let mut bind = match p {
        ArenaPlan::Fallback => return Ok(None),
        ArenaPlan::Hit { at, bind } => {
            arenas[..=at].rotate_right(1);
            bind
        }
        ArenaPlan::New {
            from,
            cap,
            replace,
            evict,
            over_bytes,
            bind,
        } => {
            let buffer = dev.new_buffer((cap * s4) as usize)?;
            counts.arenas += 1;
            // the GPU work in flight that reads a dropped arena holds its own reference
            if let Some(i) = replace {
                arenas.remove(i);
            }
            arenas.truncate(arenas.len() - evict);
            counts.evictions += evict as u64;
            counts.cap_evictions += over_bytes as u64;
            arenas.insert(
                0,
                Arena {
                    meta: ArenaMeta {
                        key,
                        version,
                        from,
                        cap,
                    },
                    src: Arc::downgrade(buf),
                    buffer,
                    filled: None,
                    busy: Vec::new(),
                },
            );
            bind
        }
    };
    let a = &mut arenas[0];
    let (copies, filled) = arena_fill(a.filled, lo, hi, buf.external);
    a.filled = filled;
    a.meta.version = version;
    if buf.external {
        a.busy.retain(|&(_, s)| s > completed);
    }
    // SAFETY: a live shared-storage MTLBuffer of `buf.len` bytes; its GPU writes completed
    // (`cpu_read_buffers`) and CPU writes happen on this thread, as for `restride`.
    let src = unsafe { std::slice::from_raw_parts(buf.buffer.contents(), buf.len as usize) };
    let layout = (base as usize, stride as usize, s4 as usize);
    let mut hit = copies == [None, None];
    for (from, to) in copies.into_iter().flatten() {
        let n = (to - from + 1) * s4;
        // SAFETY: `a.meta.from <= from` and `to < from + cap` (arena_plan), so the range lies in
        // the arena's `cap * s4` bytes (`a.buffer`'s length, also after a conflict replaced it).
        // Versioned buffers: the GPU work in flight reads vertices of this version already
        // copied, which no copy rewrites. Producer memory: a range overlapping vertices that
        // draws in flight read (`busy`) is compared first and gets a fresh arena if any of those
        // vertices would change, so the bytes under an in-flight draw are never rewritten with
        // other bytes; no draw in flight reads the rest. A region the producer discarded comes
        // back to its `Buf` only after the fence recorded when it left the region completed, so
        // its arena's busy spans have retired by then.
        let dst = |a: &Arena| unsafe {
            let at = ((from - a.meta.from) * s4) as usize;
            std::slice::from_raw_parts_mut(a.buffer.contents().add(at), n as usize)
        };
        if buf.external && busy_overlaps(&a.busy, (from, to)) {
            match restride_unless_busy(src, layout, from as usize, dst(a), &a.busy) {
                Some(0) => {
                    hit = true;
                    continue;
                }
                Some(wrote) => {
                    counts.copies += 1;
                    counts.bytes += wrote;
                    continue;
                }
                None => {
                    // a fresh arena of this draw's window only (from its binding's first
                    // vertex), not the old one's capacity; draws in flight keep the old one
                    a.meta.from = k;
                    a.meta.cap = hi + 1 - k;
                    a.buffer = dev.new_buffer((a.meta.cap * s4) as usize)?;
                    a.busy.clear();
                    bind = 0;
                    counts.arenas += 1;
                    counts.conflicts += 1;
                }
            }
        }
        restride_range(src, layout.0, layout.1, layout.2, from as usize, dst(a));
        counts.copies += 1;
        counts.bytes += n;
    }
    if hit {
        counts.hits += 1;
    }
    if buf.external {
        busy_add(&mut a.busy, (lo, hi), serial);
    }
    Ok(Some((a.buffer.clone(), bind, s4 as u32)))
}

pub struct IndexBinding {
    pub buffer: Arc<Buf>,
    pub ty: IndexType,
    pub size: u32,
    pub offset: u32,
    /// Copy of `buffer` shifted down by 2 bytes, for 16-bit draws at offsets that are
    /// 2 but not 4 aligned (Metal needs 4; D3D11 and Qt Quick use 2), with the buffer
    /// version it was made from. Built once per version: renaming the buffer or
    /// rebinding drops it, an in-place write ([`Buf::touch`]) makes it stale.
    pub shifted: Option<(Buffer, u64)>,
}

/// What one draw reads.
#[derive(Clone, Copy)]
pub enum Range {
    Vertices {
        start: u32,
        count: u32,
    },
    Indexed {
        start: u32,
        count: u32,
        base_vertex: i32,
    },
}

pub struct Bindings {
    pub state: Option<State>,
    /// The geometry shader (Ext::SetGeometryShader); part of the pipeline key.
    pub gs: Option<Arc<Shader>>,
    /// The bound geometry shader id named no usable shader: draws are dropped.
    pub gs_broken: bool,
    /// The hull and domain shaders (Ext::SetTessShaders, protocol 1.20; pass state like
    /// the geometry shader): draws with both run tessellated (`tess.rs`).
    pub tess: Option<(Arc<Shader>, Arc<Shader>)>,
    /// The bound tessellation shader ids named no usable pair: draws are dropped.
    pub tess_broken: bool,
    /// A stream-output object bound as the geometry shader (with `gs` its geometry
    /// shader, None when it passes the vertex shader's primitives through).
    pub so: Option<Arc<crate::shader::StreamOutput>>,
    /// Stream-output targets (Ext::SetStreamOutputTargets; not pass state).
    pub so_targets: [Option<Arc<Buf>>; 4],
    /// D3D12 stream-output targets (Ext::SetStreamOutputTargets12; not pass state). Some from the
    /// first one on: stream-output draws then take the origin variants (`so12.rs`).
    pub so12: Option<[Option<crate::so12::Target12>; 4]>,
    pub vbs: [Option<VertexBinding>; VERTEX_SLOTS],
    pub ib: Option<IndexBinding>,
    pub cbs: [[Cb; CB_SLOTS]; STAGES],
    pub cb_bytes: [[Vec<u8>; CB_SLOTS]; STAGES],
    pub srvs: [[Option<Arc<Texture>>; SRV_SLOTS]; STAGES],
    /// Parent textures of bound SRVs (same slots as `srvs`, for mid-pass clear/TBDR checks).
    pub srv_parents: [[Option<Arc<Texture>>; SRV_SLOTS]; STAGES],
    pub(crate) srv_bound: [u128; STAGES],
    pub samplers: [[Option<Arc<Sampler>>; SAMPLER_SLOTS]; STAGES],
    sampler_bound: [u16; STAGES],
    dirty_samplers: [u16; STAGES],
    /// A8 border remap (`a8border`): texture slots holding A8Unorm views, the bound samplers'
    /// opaque white twins and the slots that have one, and the slots the encoder holds a twin
    /// at.
    a8_srvs: [u128; STAGES],
    twins: [[Option<Arc<Sampler>>; SAMPLER_SLOTS]; STAGES],
    twin_bound: [u16; STAGES],
    twins_sent: [u16; STAGES],
    /// `Stats::a8_border_conflicts`.
    pub a8_border_conflicts: u64,
    /// `Stats::ib_bounds_queries`, `Stats::ib_indices_scanned`.
    pub ib_bounds_queries: u64,
    pub ib_indices_scanned: u64,
    /// Pixel-shader UAVs (OMSetRenderTargetsAndUnorderedAccessViews).
    pub uavs: [Option<UavBind>; UAV_SLOTS],
    dirty_uavs: bool,
    /// A draw in the open encoder wrote UAVs: the next draw starts a new encoder.
    pub ps_wrote: bool,
    /// The last mesh draw's indices hold a strip cut ([`Bindings::prepare_mesh`]): its
    /// dropped primitives would leave holes in fixed-mode stream output.
    pub(crate) mesh_cut: bool,
    /// D3D11's default sampler state, used for slots a shader reads with nothing bound.
    pub default_sampler: Arc<Sampler>,
    /// Zero textures for texture slots a shader declares with no view bound (D3D11 reads
    /// 0 there; SDL3's renderer declares its YUV planes in every shader), one per
    /// (Metal texture type, return type), made on first use.
    pub(crate) zero_textures: ZeroTextures,
    /// Depth/stencil state for passes without a depth attachment (D3D: tests pass).
    no_depth: Arc<DepthStencilState>,
    dirty_dss: bool,
    /// SetDynamic values (D3D defaults: blend factor 1, stencil ref 0).
    pub stencil_ref: u32,
    pub blend_factor: [f32; 4],
    dirty_dynamic: bool,
    /// Padded copies of short constant buffers.
    scratch: Vec<u8>,
    /// Constant data past setBytes' limit, for one draw (see `ring`); with the upload ring
    /// on (`ring::enabled`) every per-draw upload.
    pub(crate) ring: crate::ring::Transient,
    /// `ring::enabled` at creation.
    pub(crate) upload_ring: bool,
    /// (serial being encoded, last completed serial) for `ring`, set before each draw.
    pub(crate) serials: (u64, u64),
    /// Vertex strides come with each binding (setVertexBuffer:...attributeStride:),
    /// not the pipeline.
    pub dynamic_strides: bool,
    pub viewport: Option<Viewport>,
    pub scissor: Option<Rect>,
    /// VMMATE_D3D12_RASTER: viewports and scissors past the first are kept and sent
    /// (`[[viewport_array_index]]`); off, only the first is.
    pub view_arrays: bool,
    viewports_more: Vec<Viewport>,
    scissors_more: Vec<Rect>,
    /// D3D12 OMSetDepthBounds ((0, 1): off; `Ext::DepthBounds`, reset per pass).
    depth_bounds: (f32, f32),
    /// The encoder holds a range other than (0, 1).
    depth_bounds_sent: bool,
    pub pipeline: Option<Arc<Pipeline>>,
    /// A pipeline-key input changed: look the pipeline up again before the next draw.
    pub pipe_dirty: bool,
    pipe_bound: bool,
    dirty_vbs: u16,
    /// Repacked vertex buffers (strides not a multiple of 4), per slot.
    restrides: [Option<Restride>; VERTEX_SLOTS],
    /// Slots drawn from their repacked copy at the current draw.
    restrided: u16,
    pub restride_builds: u64,
    /// Repacked copies come from [`Arena`]s (FC1 Part 2, [`restride_arena_switch`]); off, each
    /// draw that needs one makes its own copy.
    pub restride_arena: bool,
    /// Draws reading past a vertex buffer's end read zeros there ([`robust_vertex_switch`]); off,
    /// they are refused.
    pub robust_vertex: bool,
    arenas: Vec<Arena>,
    pub restride_counts: RestrideCounts,
    dirty_cbs: [u16; STAGES],
    /// Bytes readable at each constant buffer slot since its last send: a shader declaring
    /// more (a sized `constant` struct may be read whole) re-sends the slot, padded.
    cb_sent: [[u32; CB_SLOTS]; STAGES],
    /// Bumped per render encoder (`dheap` declares heaps once per encoder).
    pub encoders: u64,
    dirty_srvs: [u128; STAGES],
    /// SRV slots set since the last draw, per stage (the pixel shader's SRV buffers are sent
    /// again when one of theirs changed; `dirty_srvs` stays for its texture slots).
    srv_changed: [u128; STAGES],
    dirty_view: bool,
    /// The scissor (with ScissorEnable; or every viewport's) covers no pixel: draws are skipped,
    /// stream-output draws only stream ([`Bindings::prepare`]).
    pub(crate) scissor_empty: bool,
    /// Bound views re-typed for a shader's declaration ([`adapt_view`]).
    adapted: Adapted,
    /// Draws that read a dummy texture (unbound or mismatched SRV slots).
    pub srv_substitutions: u64,
    /// Texture records (`Shader::tex_record`, metal4-encoding.md section 10), vertex and
    /// pixel stage: [`TexRecords`].
    rec: TexRecords,
    /// Texture records built and sent (`Stats::records_sent`).
    pub records_sent: u64,
    /// Constant buffer bindings sent (`Stats::cb_binds`).
    pub cb_binds: u64,
    /// Per stage, the CB slots bound as a padded copy of a short buffer (bit n: cb n): an
    /// update of that buffer must send the copy again ([`Self::buffer_updated`]).
    cb_padded: [u16; STAGES],
    /// Constant buffer slots currently bound to a protocol 1.41 `Ext::CbSlab` buffer.
    cb_slab_bound: [u16; STAGES],
    /// Padded constant buffer sends and their bytes (`Stats::cb_pad_binds`).
    pub cb_pad_binds: u64,
    pub cb_pad_bytes: u64,
    /// Buffers sent padded that may grow ([`want_grow`]), with the size each needs.
    pub(crate) cb_grow: Vec<(Arc<Buf>, u64)>,
    /// Test-only fault injection (never set in production): causes the next [`Self::prepare`]
    /// call to fail after `open_pass()` to verify G-COVER's post-open rollback (880 M1).
    pub(crate) force_prepare_fail_once: bool,
}

/// Texture-record state of the vertex (0) and pixel (1) stages.
#[derive(Default)]
struct TexRecords {
    /// The stage's buffer(TEXTURE_RECORD_SLOT) holds the record built for the bound
    /// shader in this encoder; cleared by anything else that may write that slot (a new
    /// encoder, a shader change, cb13, heap arguments, a tessellated draw's domain
    /// stage).
    valid: [bool; 2],
    /// SRV slots set since the stage's record was built.
    changed: [u128; 2],
    /// MTLTexture ids declared (`Enc::use_textures`) in render encoder `epoch`, each with the
    /// stage it was declared for in its low bit (0 vertex, 1 fragment; objects are aligned).
    declared: std::collections::HashSet<usize, std::hash::BuildHasherDefault<crate::IdHasher>>,
    /// Per stage, per record entry: the texture it last held (weakly) and its
    /// `MTLResourceID`, so an unchanged entry costs no `gpuResourceID` message.
    ids: [Vec<(std::sync::Weak<Texture>, u64)>; 2],
    epoch: u64,
    /// Scratch: the record's bytes and the textures newly declared for it (capacity kept).
    bytes: Vec<u8>,
    fresh: Vec<Arc<Texture>>,
    /// Textures declared so far (`Stats::record_declares`).
    declares: u64,
}

/// Zero textures by (type, return type) (`Bindings::zero_texture`), and how long making a
/// GPU-made one may wait with `VMMATE_GPU_SYNC_TIMEOUT` on.
pub(crate) struct ZeroTextures {
    cache: Vec<((TextureType, u8), Arc<Texture>)>,
    /// The executor's bounded wait ([`crate::Executor::gpu_wait`]), which it sets whenever its
    /// hang state changes: a single poll once the GPU is known hung.
    pub(crate) wait: std::time::Duration,
    /// A wait timed out since the executor last looked: a miss for its hang latch
    /// (`Executor::report`).
    pub(crate) missed: bool,
    /// A wait timed out and the GPU has not completed anything since: while the hang is latched
    /// (`wait` zero), no further texture is made and no clear is committed onto the hung queue.
    pub(crate) timed_out: bool,
}

impl ZeroTextures {
    fn new() -> ZeroTextures {
        ZeroTextures {
            cache: Vec::new(),
            wait: crate::fences::GPU_WAIT,
            missed: false,
            timed_out: false,
        }
    }
}

/// Views of bound SRVs re-typed for a shader's declaration: (source, type, view).
type Adapted = Vec<(std::sync::Weak<Texture>, TextureType, Arc<Texture>)>;

/// A view of `t` as type `ty` when Metal allows it (cube -> cube array, 2D <-> 2D array
/// of one slice, cube array of one cube -> cube), cached per source while it lives.
fn adapt_view(cache: &mut Adapted, t: &Arc<Texture>, ty: TextureType) -> Option<Arc<Texture>> {
    use TextureType::*;
    let from = t.texture_type();
    let ok = matches!(
        (from, ty),
        (Cube, CubeArray) | (CubeArray, Cube) | (D2, D2Array) | (D2Array, D2)
    );
    if !ok {
        return None;
    }
    cache.retain(|(w, _, _)| w.strong_count() > 0);
    if let Some((_, _, v)) = cache
        .iter()
        .find(|(w, k, _)| *k == ty && w.upgrade().is_some_and(|s| Arc::ptr_eq(&s, t)))
    {
        return Some(v.clone());
    }
    let v = Arc::new(t.view(t.format(), ty, 0..t.levels(), 0..t.slices()).ok()?);
    if cache.len() >= 256 {
        cache.remove(0);
    }
    cache.push((Arc::downgrade(t), ty, v.clone()));
    Some(v)
}

/// `v` as u32, saturating (buffer byte counts for 32-bit shader bounds checks).
fn clamp_u32(v: u64) -> u32 {
    u32::try_from(v).unwrap_or(u32::MAX)
}

fn bits16(m: u16) -> impl Iterator<Item = usize> {
    (0..16).filter(move |i| m & (1 << i) != 0)
}

/// The log line for a comparison slot bound to a non-depth texture: the shader (stage, bytecode
/// hash and length as pipeline manifests name it), its slot and declared type, and what is bound
/// there (type, format, size).
fn non_depth_line(
    stage: impl std::fmt::Debug,
    (hash, len): (u64, u32),
    slot: usize,
    declared: Option<TextureType>,
    bound: Option<(TextureType, PixelFormat, u32, u32)>,
) -> String {
    let bound = match bound {
        Some((ty, format, w, h)) => format!("{ty:?} {format:?} {w}x{h}"),
        None => "nothing".into(),
    };
    let declared = declared.map_or("no type".into(), |t| format!("{t:?}"));
    format!(
        "comparison sampling of a non-depth texture: {stage:?} shader {hash:016x}/{len} t{slot} declares {declared}, bound {bound}"
    )
}

/// Logs [`non_depth_line`] for a refused draw or dispatch, each distinct line once (at most 64).
#[cold]
pub(crate) fn note_non_depth(sh: &Shader, slot: usize, bound: Option<&Texture>) {
    use std::sync::Mutex;
    static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let line = non_depth_line(
        sh.stage,
        (sh.sref.hash, sh.sref.len),
        slot,
        sh.texture_types
            .iter()
            .find(|(r, _)| *r as usize == slot)
            .map(|t| t.1),
        bound.map(|t| (t.texture_type(), t.format(), t.width(), t.height())),
    );
    if let Ok(mut s) = SEEN.lock()
        && s.len() < 64
        && !s.contains(&line)
    {
        eprintln!("vmmate-gpu: {line}");
        s.push(line);
    }
}

/// Zero texture return type of a depth slot (comparison sampling: a Depth32Float texture).
pub(crate) const ZERO_DEPTH: u8 = 3;

/// (Metal texture type, return type: 0 float, 1 uint, 2 sint, [`ZERO_DEPTH`]) of the zero
/// texture for texture slot `n` of `sh`; None for types without one (3D depth).
pub(crate) fn zero_texture_kind(sh: &Shader, n: usize) -> Option<(TextureType, u8)> {
    let ty = sh.texture_types.iter().find(|(r, _)| *r as usize == n)?.1;
    if sh.depth_textures & (1u128 << n) != 0 {
        // a depth texture of the slot's type (Metal compares only on depth textures)
        return matches!(
            ty,
            TextureType::D2 | TextureType::D2Array | TextureType::Cube | TextureType::CubeArray
        )
        .then_some((ty, ZERO_DEPTH));
    }
    if !matches!(
        ty,
        TextureType::D2
            | TextureType::D2Array
            | TextureType::D2Multisample
            | TextureType::Cube
            | TextureType::CubeArray
            | TextureType::D3
            | TextureType::TextureBuffer
    ) {
        return None;
    }
    let comp = if sh.uint_textures & (1 << n) != 0 {
        1
    } else if sh.sint_textures & (1 << n) != 0 {
        2
    } else {
        0
    };
    Some((ty, comp))
}

pub(crate) fn bits128(mut m: u128) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        if m == 0 {
            return None;
        }
        let i = m.trailing_zeros() as usize;
        m &= m - 1;
        Some(i)
    })
}

/// Texture slots 112-127: typed UAVs u0-u15 (`UAV_TEXTURE_SLOT_BASE`), or SRVs t112-t127
/// of shaders without a typed UAV on the same slot (the translators refuse a collision).
pub(crate) const UAV_TEXTURE_SLOTS: u128 = !0u128 << UAV_TEXTURE_SLOT_BASE;

impl Bindings {
    pub fn new(default_sampler: Arc<Sampler>, no_depth: Arc<DepthStencilState>) -> Self {
        Bindings {
            state: None,
            gs: None,
            gs_broken: false,
            tess: None,
            tess_broken: false,
            so: None,
            so_targets: [const { None }; 4],
            so12: None,
            vbs: [const { None }; VERTEX_SLOTS],
            ib: None,
            cbs: [const { [const { Cb::None }; CB_SLOTS] }; STAGES],
            cb_bytes: [const { [const { Vec::new() }; CB_SLOTS] }; STAGES],
            srvs: [const { [const { None }; SRV_SLOTS] }; STAGES],
            srv_parents: [const { [const { None }; SRV_SLOTS] }; STAGES],
            srv_bound: [0; STAGES],
            samplers: [const { [const { None }; SAMPLER_SLOTS] }; STAGES],
            sampler_bound: [0; STAGES],
            dirty_samplers: [u16::MAX; STAGES],
            a8_srvs: [0; STAGES],
            twins: [const { [const { None }; SAMPLER_SLOTS] }; STAGES],
            twin_bound: [0; STAGES],
            twins_sent: [0; STAGES],
            a8_border_conflicts: 0,
            ib_bounds_queries: 0,
            ib_indices_scanned: 0,
            uavs: [const { None }; UAV_SLOTS],
            dirty_uavs: true,
            ps_wrote: false,
            mesh_cut: false,
            default_sampler,
            zero_textures: ZeroTextures::new(),
            no_depth,
            dirty_dss: true,
            stencil_ref: 0,
            blend_factor: [1.0; 4],
            dirty_dynamic: true,
            scratch: Vec::new(),
            ring: if crate::ring::enabled() {
                crate::ring::Transient::upload_ring(crate::ring::RING_CHUNK, crate::ring::budget())
            } else {
                crate::ring::Transient::default()
            },
            upload_ring: crate::ring::enabled(),
            serials: (0, 0),
            dynamic_strides: false,
            viewport: None,
            scissor: None,
            view_arrays: false,
            viewports_more: Vec::new(),
            scissors_more: Vec::new(),
            depth_bounds: (0.0, 1.0),
            depth_bounds_sent: false,
            pipeline: None,
            pipe_dirty: true,
            pipe_bound: false,
            dirty_vbs: 0,
            restrides: [const { None }; VERTEX_SLOTS],
            restrided: 0,
            restride_builds: 0,
            restride_arena: false,
            robust_vertex: true,
            arenas: Vec::new(),
            restride_counts: RestrideCounts::default(),
            dirty_cbs: [0; STAGES],
            cb_sent: [[0; CB_SLOTS]; STAGES],
            encoders: 0,
            dirty_srvs: [0; STAGES],
            srv_changed: [0; STAGES],
            dirty_view: true,
            scissor_empty: false,
            adapted: Vec::new(),
            srv_substitutions: 0,
            rec: TexRecords::default(),
            records_sent: 0,
            cb_binds: 0,
            cb_padded: [0; STAGES],
            cb_slab_bound: [0; STAGES],
            cb_pad_binds: 0,
            cb_pad_bytes: 0,
            cb_grow: Vec::new(),
            force_prepare_fail_once: false,
        }
    }

    /// The repack counters with the arenas kept now ([`RestrideCounts::live`]).
    pub fn restride_stats(&self) -> RestrideCounts {
        RestrideCounts {
            live: self.arenas.len() as u64,
            live_bytes: self.arenas.iter().map(|a| a.meta.bytes()).sum(),
            ..self.restride_counts
        }
    }

    /// The tessellation stages (both or neither).
    pub fn set_tess(&mut self, t: Option<(Arc<Shader>, Arc<Shader>)>) {
        let same = match (&self.tess, &t) {
            (Some(a), Some(b)) => Arc::ptr_eq(&a.0, &b.0) && Arc::ptr_eq(&a.1, &b.1),
            (None, None) => true,
            _ => false,
        };
        if !same {
            self.tess = t;
            self.pipe_dirty = true;
        }
    }

    /// Unbinds everything (the producer's passes are self-contained: each BeginPass
    /// starts with nothing bound and the producer re-sends what the pass needs). Keeps
    /// allocations (inline constant buffers keep their capacity).
    pub fn reset(&mut self) {
        self.state = None;
        self.gs = None;
        self.tess = None;
        self.tess_broken = false;
        self.gs_broken = false;
        self.so = None;
        self.vbs = [const { None }; VERTEX_SLOTS];
        self.ib = None;
        self.cbs = [const { [const { Cb::None }; CB_SLOTS] }; STAGES];
        self.cb_slab_bound = [0; STAGES];
        for stage in 0..STAGES {
            for n in bits128(self.srv_bound[stage]) {
                self.srvs[stage][n] = None;
                self.srv_parents[stage][n] = None;
            }
        }
        self.srv_bound = [0; STAGES];
        self.a8_srvs = [0; STAGES];
        self.samplers = [const { [const { None }; SAMPLER_SLOTS] }; STAGES];
        self.sampler_bound = [0; STAGES];
        self.twins = [const { [const { None }; SAMPLER_SLOTS] }; STAGES];
        self.twin_bound = [0; STAGES];
        self.uavs = [const { None }; UAV_SLOTS];
        self.viewport = None;
        self.scissor = None;
        self.viewports_more.clear();
        self.scissors_more.clear();
        self.depth_bounds = (0.0, 1.0);
        self.stencil_ref = 0;
        self.blend_factor = [1.0; 4];
        self.pipe_dirty = true;
        // a pass merged into the open encoder (`passopt`) keeps the encoder's range: what was
        // sent stays known, so the next draw sends (0, 1)
        let bounds_sent = self.depth_bounds_sent;
        self.encoder_changed();
        self.depth_bounds_sent = bounds_sent;
    }

    /// A new encoder starts with no state: everything bound must be sent again.
    /// Constant buffer slot `n` of `stage` must be sent again (its buffer index was used by
    /// something else, `dheap`'s heap arguments).
    pub fn cb_dirty(&mut self, stage: usize, n: usize) {
        if let Some(d) = self.dirty_cbs.get_mut(stage) {
            *d |= 1u16.checked_shl(n as u32).unwrap_or(0);
        }
        // cb13's buffer index holds the stage's texture record too
        if n == 13
            && let Some(v) = self.rec.valid.get_mut(stage)
        {
            *v = false;
        }
    }

    pub fn encoder_changed(&mut self) {
        self.encoders = self.encoders.wrapping_add(1);
        self.pipe_bound = false;
        self.dirty_vbs = u16::MAX;
        self.dirty_cbs = [u16::MAX; STAGES];
        self.dirty_srvs = self.srv_bound;
        self.dirty_samplers = [u16::MAX; STAGES];
        self.twins_sent = [0; STAGES];
        self.dirty_uavs = true;
        self.ps_wrote = false;
        self.dirty_view = true;
        self.depth_bounds_sent = false;
        self.dirty_dss = true;
        self.dirty_dynamic = true;
        self.rec.valid = [false; 2];
    }

    /// A tessellated draw bound the domain shader's resources and scratch buffers on the
    /// vertex stage: the vertex shader's must be sent again before a plain draw.
    pub fn vertex_stage_clobbered(&mut self) {
        self.dirty_vbs = u16::MAX;
        self.dirty_cbs[0] = u16::MAX;
        self.dirty_srvs[0] = self.srv_bound[0];
        self.dirty_samplers[0] = u16::MAX;
        self.twins_sent[0] = 0;
        self.rec.valid[0] = false;
    }

    /// The vertex kernel's draw constants of a tessellated draw (`tess.rs`): `patches`
    /// patches per instance, the vertex buffers it pulls from (slot, buffer, offset) and
    /// the index buffer (None: not indexed). Fetches are bounded by the sizes (robust input
    /// assembly, as the geometry path).
    #[allow(clippy::type_complexity, reason = "the draw's three parts, used once")]
    pub fn tess_draw(
        &self,
        op: u16,
        range: Range,
        instances: (u32, u32),
        used_slots: u16,
        patches: u32,
    ) -> Result<
        (
            vmmate_dxbc::msl::gs::GsDraw,
            Vec<(u32, Buffer, usize)>,
            Option<Buffer>,
        ),
        ExecError,
    > {
        let mut d = vmmate_dxbc::msl::gs::GsDraw {
            instances: instances.1,
            start_instance: instances.0,
            prims: patches,
            ..Default::default()
        };
        let mut vbs = Vec::new();
        for s in bits16(used_slots) {
            let vb = self.vbs[s].as_ref().ok_or(ExecError::Unbound {
                op,
                what: "vertex buffer",
                slot: s as u32,
            })?;
            vbs.push((s as u32, vb.buffer.buffer.clone(), vb.offset as usize));
            d.strides[s] = vb.stride;
            d.vb_bytes[s] = clamp_u32(vb.end().saturating_sub(u64::from(vb.offset)));
        }
        let ib = match range {
            Range::Vertices { start, .. } => {
                d.start_vertex = start;
                None
            }
            Range::Indexed {
                start, base_vertex, ..
            } => {
                let ib = self.ib.as_ref().ok_or(ExecError::Unbound {
                    op,
                    what: "index buffer",
                    slot: 0,
                })?;
                d.index_size = ib.size;
                d.index_offset = ib.offset.saturating_add(start.saturating_mul(ib.size));
                d.ib_bytes = clamp_u32(ib.buffer.len);
                d.base_vertex = base_vertex;
                Some(ib.buffer.buffer.clone())
            }
        };
        Ok((d, vbs, ib))
    }

    pub fn set_gs(&mut self, gs: Option<Arc<Shader>>) {
        self.set_gs_so(gs, None);
    }

    /// The geometry stage: a geometry shader, a stream-output object (with its geometry
    /// shader, or none when it passes the vertex shader through), or nothing.
    pub fn set_gs_so(
        &mut self,
        gs: Option<Arc<Shader>>,
        so: Option<Arc<crate::shader::StreamOutput>>,
    ) {
        let same = match (&self.gs, &gs) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        let same_so = match (&self.so, &so) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if !same || !same_so {
            self.gs = gs;
            self.so = so;
            self.pipe_dirty = true;
        }
    }

    pub fn set_uav(&mut self, slot: usize, u: Option<UavBind>) {
        self.uavs[slot] = u;
        self.dirty_uavs = true;
    }

    pub fn set_pipeline(&mut self, p: Arc<Pipeline>) {
        if !self
            .pipeline
            .as_ref()
            .is_some_and(|old| Arc::ptr_eq(old, &p))
        {
            self.pipeline = Some(p);
            self.pipe_bound = false;
        }
        self.pipe_dirty = false;
    }

    /// ST-2 `VMMATE_GPU_CB_KEEP` (default on, `0` off): constant buffers stay bound across
    /// a shader change instead of being sent again.
    fn cb_keep() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| {
            crate::allon::on_value(vmmate_brand::var("VMMATE_GPU_CB_KEEP").ok().as_deref())
        })
    }

    /// ST-3 `VMMATE_GPU_RECORD_STAGE` (default on, `0` off): texture records declare their
    /// textures for the record's own stage only, not for vertex and fragment both.
    fn record_stage() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| {
            crate::allon::on_value(vmmate_brand::var("VMMATE_GPU_RECORD_STAGE").ok().as_deref())
        })
    }

    pub fn set_state(&mut self, s: Option<State>) {
        self.state = s;
        self.pipe_dirty = true;
        self.dirty_view = true;
        self.dirty_dss = true;
        // Constant buffers stay bound across the pipeline change (Metal keeps an encoder's
        // buffer bindings): a shader declaring a larger buffer than was sent gets it again
        // padded (`grown` at the draw), and cb13 under a texture record is handled there too.
        // This holds because the draw's CB loop is the only writer of the vertex and fragment
        // buffer(CBUFFER_SLOT_BASE..) slots: any other writer must mark the slot dirty.
        if !Self::cb_keep() {
            self.dirty_cbs = [u16::MAX; STAGES];
        }
        // The new shaders may use other UAV slots
        self.dirty_uavs = true;
        // texture(112-127) holds the previous shaders' typed UAVs or SRVs t112-t127
        for d in &mut self.dirty_srvs {
            *d |= UAV_TEXTURE_SLOTS;
        }
        self.rec.valid = [false; 2];
    }

    /// Buffer `b` was updated in place (a CPU write or a blit into the same MTLBuffer): CB
    /// slots bound as a padded copy of it are sent again at the next draw (a plain binding
    /// reads the buffer itself).
    pub fn buffer_updated(&mut self, b: &Arc<Buf>) {
        for (stage, padded) in self.cb_padded.iter().enumerate() {
            for n in bits16(*padded).filter(|n| *n < CB_SLOTS) {
                if matches!(&self.cbs[stage][n], Cb::Buffer(x, _, _) if Arc::ptr_eq(x, b)) {
                    self.dirty_cbs[stage] |= 1 << n;
                }
            }
        }
    }

    /// A buffer was renamed: every binding of `old` now uses `new` (sent again at the
    /// next draw).
    pub fn replace_buffer(&mut self, old: &Arc<Buf>, new: &Arc<Buf>) {
        for t in self.so_targets.iter_mut().flatten() {
            if Arc::ptr_eq(t, old) {
                *t = new.clone();
            }
        }
        for (s, vb) in self.vbs.iter_mut().enumerate() {
            if let Some(vb) = vb
                && Arc::ptr_eq(&vb.buffer, old)
            {
                vb.buffer = new.clone();
                self.dirty_vbs |= 1 << s;
            }
        }
        if let Some(ib) = &mut self.ib
            && Arc::ptr_eq(&ib.buffer, old)
        {
            ib.buffer = new.clone();
            ib.shifted = None;
        }
        for (stage, cbs) in self.cbs.iter_mut().enumerate() {
            for (n, cb) in cbs.iter_mut().enumerate() {
                if let Cb::Buffer(b, _, _) = cb
                    && Arc::ptr_eq(b, old)
                {
                    *b = new.clone();
                    self.dirty_cbs[stage] |= 1 << n;
                }
            }
        }
    }

    /// A texture (or view) was recreated: shader resource bindings of `old` now use
    /// `new` (sent again at the next draw).
    pub fn replace_texture(&mut self, old: &Arc<Texture>, new: &Arc<Texture>) {
        for stage in 0..STAGES {
            for n in bits128(self.srv_bound[stage]) {
                let mut changed = false;
                if self.srvs[stage][n]
                    .as_ref()
                    .is_some_and(|t| Arc::ptr_eq(t, old))
                {
                    self.srvs[stage][n] = Some(new.clone());
                    self.a8_srvs[stage] &= !(1 << n);
                    self.a8_srvs[stage] |= u128::from(new.format() == PixelFormat::A8Unorm) << n;
                    changed = true;
                }
                if self.srv_parents[stage][n]
                    .as_ref()
                    .is_some_and(|p| Arc::ptr_eq(p, old))
                {
                    self.srv_parents[stage][n] = Some(new.clone());
                    changed = true;
                }
                if changed {
                    self.dirty_srvs[stage] |= 1 << n;
                    self.srv_changed[stage] |= 1 << n;
                    if let Some(c) = self.rec.changed.get_mut(stage) {
                        *c |= 1 << n;
                    }
                }
            }
        }
        if replace_uav_textures(&mut self.uavs, old, new) {
            self.dirty_uavs = true;
        }
    }

    pub fn set_dynamic(&mut self, blend_factor: [f32; 4], stencil_ref: u32) {
        self.blend_factor = blend_factor;
        self.stencil_ref = stencil_ref;
        self.dirty_dynamic = true;
    }

    /// `Ext::VertexBufferSizes`: the bytes slot `slot`'s binding may read (no binding: nothing).
    pub fn set_vb_size(&mut self, slot: usize, size: u32) {
        if let Some(vb) = self.vbs[slot].as_mut() {
            vb.size = size;
        }
    }

    pub fn set_vb(&mut self, slot: usize, vb: Option<VertexBinding>) {
        let old = self.vbs[slot].as_ref().map_or(0, |v| v.stride);
        let new = vb.as_ref().map_or(0, |v| v.stride);
        if old != new && !self.dynamic_strides {
            self.pipe_dirty = true;
        }
        self.vbs[slot] = vb;
        self.dirty_vbs |= 1 << slot;
    }

    pub fn set_cb(&mut self, stage: usize, slot: usize, cb: Cb) {
        let slab = matches!(&cb, Cb::Buffer(b, _, _) if b.is_cb_slab());
        self.cbs[stage][slot] = cb;
        self.dirty_cbs[stage] |= 1 << slot;
        self.cb_padded[stage] &= !(1 << slot);
        if slab {
            self.cb_slab_bound[stage] |= 1 << slot;
        } else {
            self.cb_slab_bound[stage] &= !(1 << slot);
        }
    }

    /// [`Self::set_cb`], returning what the slot held.
    pub fn replace_cb(&mut self, stage: usize, slot: usize, cb: Cb) -> Cb {
        let slab = matches!(&cb, Cb::Buffer(b, _, _) if b.is_cb_slab());
        self.dirty_cbs[stage] |= 1 << slot;
        self.cb_padded[stage] &= !(1 << slot);
        if slab {
            self.cb_slab_bound[stage] |= 1 << slot;
        } else {
            self.cb_slab_bound[stage] &= !(1 << slot);
        }
        std::mem::replace(&mut self.cbs[stage][slot], cb)
    }

    /// Whether any graphics constant-buffer slot currently holds an `Ext::CbSlab` buffer.
    pub fn has_cb_slab(&self) -> bool {
        self.cb_slab_bound.iter().any(|&m| m != 0)
    }

    /// Inline constants: copied into a per-slot buffer that keeps its capacity.
    pub fn set_cb_bytes(&mut self, stage: usize, slot: usize, bytes: &[u8]) {
        if bytes.is_empty() {
            return self.set_cb(stage, slot, Cb::None);
        }
        let v = &mut self.cb_bytes[stage][slot];
        v.clear();
        v.extend_from_slice(bytes);
        vmmate_bstats::unix::add(vmmate_bstats::col::COPY_BYTES, bytes.len() as u64);
        vmmate_bstats::unix::add(vmmate_bstats::col::COPY_CB_BYTES, bytes.len() as u64);
        self.set_cb(stage, slot, Cb::Bytes);
    }

    pub fn set_srv(
        &mut self,
        stage: usize,
        slot: usize,
        t: Option<Arc<Texture>>,
        parent: Option<Arc<Texture>>,
    ) {
        let bit = 1u128 << slot;
        if t.is_some() {
            self.srv_bound[stage] |= bit;
        } else {
            self.srv_bound[stage] &= !bit;
        }
        if t.as_ref()
            .is_some_and(|t| t.format() == PixelFormat::A8Unorm)
        {
            self.a8_srvs[stage] |= bit;
        } else {
            self.a8_srvs[stage] &= !bit;
        }
        self.srvs[stage][slot] = t;
        self.srv_parents[stage][slot] = parent;
        self.dirty_srvs[stage] |= bit;
        self.srv_changed[stage] |= bit;
        if let Some(c) = self.rec.changed.get_mut(stage) {
            *c |= bit;
        }
    }

    /// `twin`: the sampler's opaque white twin for A8 views (`a8border`), when it has one.
    pub fn set_sampler(
        &mut self,
        stage: usize,
        slot: usize,
        s: Option<Arc<Sampler>>,
        twin: Option<Arc<Sampler>>,
    ) {
        let bit = 1u16 << slot;
        if s.is_some() {
            self.sampler_bound[stage] |= bit;
        } else {
            self.sampler_bound[stage] &= !bit;
        }
        if twin.is_some() {
            self.twin_bound[stage] |= bit;
        } else {
            self.twin_bound[stage] &= !bit;
        }
        self.samplers[stage][slot] = s;
        self.twins[stage][slot] = twin;
        self.dirty_samplers[stage] |= bit;
    }

    pub fn set_viewport(&mut self, v: Option<Viewport>) {
        self.viewport = v;
        self.dirty_view = true;
    }

    pub fn set_scissor(&mut self, r: Option<Rect>) {
        self.scissor = r;
        self.dirty_view = true;
    }

    /// RSSetViewports: the first goes to [`Self::set_viewport`]; the rest are kept only with
    /// [`Self::view_arrays`] (at most 16, the decoder's limit).
    pub fn set_viewports(&mut self, vs: impl Iterator<Item = Viewport>) {
        let mut vs = vs;
        self.set_viewport(vs.next());
        self.viewports_more.clear();
        if self.view_arrays {
            self.viewports_more.extend(vs.take(15));
        }
    }

    pub fn set_scissors(&mut self, rs: impl Iterator<Item = Rect>) {
        let mut rs = rs;
        self.set_scissor(rs.next());
        self.scissors_more.clear();
        if self.view_arrays {
            self.scissors_more.extend(rs.take(15));
        }
    }

    /// The depth bounds test is on (it reads the depth attachment).
    pub fn depth_bounds_on(&self) -> bool {
        self.depth_bounds != (0.0, 1.0)
    }

    /// `Ext::DepthBounds` (0 <= min <= max <= 1, checked by the decoder).
    pub fn set_depth_bounds(&mut self, min: f32, max: f32) {
        self.depth_bounds = (min, max);
        self.dirty_view = true;
    }

    /// What texture slot `n` of `sh` (declared `ty`) reads when `bound` is missing or of
    /// another type: a view of a compatible type (a cube bound where the shader declares a
    /// cube array, 2D <-> 2D array: D3D hardware reads it as the declared type; Metal needs
    /// a view of that type), else a zero texture of the declared type.
    /// A view of UAV texture `t` as `ty` ([`uav_adaptable`]), cached while `t` lives.
    pub(crate) fn adapt_uav(&mut self, t: &Arc<Texture>, ty: TextureType) -> Option<Arc<Texture>> {
        adapt_view(&mut self.adapted, t, ty)
    }

    pub(crate) fn substitute_texture(
        &mut self,
        op: u16,
        dev: &Device,
        sh: &Shader,
        (n, ty): (usize, TextureType),
        bound: Option<&Arc<Texture>>,
    ) -> Result<Arc<Texture>, ExecError> {
        Self::substitute(
            (&mut self.adapted, &mut self.zero_textures),
            op,
            dev,
            sh,
            (n, ty),
            bound,
        )
    }

    fn substitute(
        (adapted, zeros): (&mut Adapted, &mut ZeroTextures),
        op: u16,
        dev: &Device,
        sh: &Shader,
        (n, ty): (usize, TextureType),
        bound: Option<&Arc<Texture>>,
    ) -> Result<Arc<Texture>, ExecError> {
        if let Some(t) = bound.and_then(|t| adapt_view(adapted, t, ty)) {
            return Ok(t);
        }
        let kind = zero_texture_kind(sh, n).ok_or(ExecError::Unsupported {
            op,
            what: "zero texture for an unbound or mismatched slot",
        })?;
        Self::zero_texture(zeros, dev, kind).map_err(|msg| ExecError::Metal { op, msg })
    }

    /// The 1-texel (per face/slice) zero texture of `kind` (see [`zero_texture_kind`]).
    fn zero_texture(
        zeros: &mut ZeroTextures,
        dev: &Device,
        (ty, comp): (TextureType, u8),
    ) -> Result<Arc<Texture>, String> {
        let cache = &mut zeros.cache;
        if let Some((_, t)) = cache.iter().find(|(k, _)| *k == (ty, comp)) {
            return Ok(t.clone());
        }
        let (format, bpp) = match comp {
            1 => (PixelFormat::Rgba32Uint, 16),
            2 => (PixelFormat::Rgba32Sint, 16),
            ZERO_DEPTH => (PixelFormat::Depth32Float, 4),
            _ => (PixelFormat::Rgba8Unorm, 4),
        };
        if comp == ZERO_DEPTH || ty == TextureType::D2Multisample {
            if zeros.timed_out && zeros.wait.is_zero() {
                return Err(
                    "zero texture: not made while the GPU is hung (an earlier one timed out)"
                        .into(),
                );
            }
            let made =
                Self::zero_gpu_texture(dev, ty, format, bpp, (zeros.wait, &mut zeros.missed));
            zeros.timed_out |= zeros.missed;
            let t = Arc::new(made?);
            cache.push(((ty, comp), t.clone()));
            return Ok(t);
        }
        if ty == TextureType::TextureBuffer {
            // One zero texel over a zeroed buffer of its own (the texture keeps its
            // buffer): the shader's loads are bounds-checked against its width, so every
            // index reads zeros, as an unbound D3D buffer view does.
            let b = dev.new_buffer_with_bytes(&[0u8; 256])?;
            let t = Arc::new(b.texture_view(dev, format, 0, 1, TextureUsage::SHADER_READ)?);
            cache.push(((ty, comp), t.clone()));
            return Ok(t);
        }
        let slices = if matches!(ty, TextureType::Cube | TextureType::CubeArray) {
            6
        } else {
            1
        };
        let t = dev.new_texture(&TextureDesc {
            ty,
            format,
            width: 1,
            height: 1,
            depth: 1,
            levels: 1,
            slices,
            samples: 1,
            usage: TextureUsage::SHADER_READ,
            storage: StorageMode::Shared,
            cpu_optimized: false,
        })?;
        let zero = [0u8; 16];
        for slice in 0..slices {
            t.upload_to(0, slice, (0, 0, 1, 1), &zero[..bpp], bpp)?;
        }
        let t = Arc::new(t);
        cache.push(((ty, comp), t.clone()));
        Ok(t)
    }

    /// A GPU-only (private) 1-texel zero texture: depth (each face/slice written with NaN from
    /// a buffer by a blit) or multisampled (4 samples, cleared by a render pass), made
    /// once per kind on a queue of its own and waited for: with `VMMATE_GPU_SYNC_TIMEOUT` on, for
    /// at most `wait`, a timeout setting `missed` for the executor's hang latch.
    fn zero_gpu_texture(
        dev: &Device,
        ty: TextureType,
        format: PixelFormat,
        bpp: usize,
        (wait, missed): (std::time::Duration, &mut bool),
    ) -> Result<Texture, String> {
        let ms = ty == TextureType::D2Multisample;
        let slices = if matches!(ty, TextureType::Cube | TextureType::CubeArray) {
            6
        } else {
            1
        };
        let t = dev.new_texture(&TextureDesc {
            ty,
            format,
            width: 1,
            height: 1,
            depth: 1,
            levels: 1,
            slices,
            samples: if ms { 4 } else { 1 },
            usage: if ms {
                TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET
            } else {
                TextureUsage::SHADER_READ
            },
            storage: StorageMode::Private,
            cpu_optimized: false,
        })?;
        let queue = dev.new_queue()?;
        let mut cb = queue.command_buffer();
        if ms {
            let colors = [Some(vmmate_metal::ColorTarget {
                texture: &t,
                load: vmmate_metal::Load::Clear([0.0; 4]),
                layers: vmmate_metal::Layers::SINGLE,
            })];
            cb.render_pass(&vmmate_metal::RenderPass::colors(&colors));
        } else {
            // a NaN depth: every ordered comparison is false, so comparison sampling returns
            // 0 for LESS..GEQUAL as an unbound D3D view does (NOT_EQUAL and ALWAYS: 1)
            let nan = f32::NAN.to_bits().to_le_bytes();
            let zero = dev.new_buffer_with_bytes(&[nan, nan, nan, nan].concat())?;
            for slice in 0..slices {
                cb.blit()
                    .copy_buffer_to_texture(&zero, 0, bpp, &t, 0, slice, (0, 0, 1, 1))?;
            }
        }
        cb.end_encoding();
        cb.commit();
        if !crate::sync_timeout_on() {
            cb.wait()?;
            return Ok(t);
        }
        if let Some(r) = cb.wait_for(wait) {
            r?;
            return Ok(t);
        }
        *missed = true;
        let msg = format!(
            "zero texture: GPU work did not complete in time ({})",
            cb.status_text()
        );
        static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            vmmate_gpucmd::diag::line(
                "vmmate-gpu: ",
                format_args!("{msg} (VMMATE_GPU_SYNC_TIMEOUT; logged once)"),
            );
        }
        Err(msg)
    }

    /// Shared index-range validation used by both [`Self::prepare`] and
    /// [`Self::can_prepare_cover`] so index bounds/alignment checks cannot drift (880 M1).
    fn validate_ib_range(
        &self,
        op: u16,
        state: &State,
        range: Range,
        stats: Option<(&mut u64, &mut u64)>,
        cover_completed: Option<u64>,
    ) -> Result<Option<(u64, u64)>, ExecError> {
        let unbound = |what, slot: usize| ExecError::Unbound {
            op,
            what,
            slot: slot as u32,
        };
        let oob = |what, slot: usize| ExecError::OutOfRange {
            op,
            what,
            slot: slot as u32,
        };
        match range {
            Range::Vertices { start, count } => {
                if count == 0 {
                    return Ok(None);
                }
                let last = u64::from(start)
                    .checked_add(u64::from(count - 1))
                    .ok_or_else(|| oob("vertex buffer", 0))?;
                Ok(Some((u64::from(start), last)))
            }
            Range::Indexed {
                start,
                count,
                base_vertex,
            } => {
                if count == 0 {
                    return Ok(None);
                }
                let ib = self.ib.as_ref().ok_or_else(|| unbound("index buffer", 0))?;
                if let Some(completed) = cover_completed {
                    // Reject externally-written producer rings (TOCTOU/race; RP2 H5) and
                    // in-flight GPU writes before `index_bounds` reads CPU contents.
                    if ib.buffer.external || ib.buffer.last_gpu_write_for_read() > completed {
                        return Err(oob("index buffer", 0));
                    }
                }
                let off = u64::from(ib.offset)
                    .checked_add(u64::from(start).saturating_mul(u64::from(ib.size)))
                    .ok_or_else(|| oob("index buffer", 0))?;
                if !off.is_multiple_of(u64::from(ib.size)) {
                    // D3D11 requires index-size alignment too; 2-but-not-4 aligned 16-bit
                    // offsets are drawn from a shifted copy (IndexBinding::shifted).
                    return Err(ExecError::Unsupported {
                        op,
                        what: "index buffer offset not a multiple of the index size",
                    });
                }
                let bytes = u64::from(count).saturating_mul(u64::from(ib.size));
                if off.checked_add(bytes).is_none_or(|e| e > ib.buffer.len) {
                    return Err(oob("index buffer", 0));
                }
                let strip = matches!(
                    state.primitive,
                    Primitive::LineStrip | Primitive::TriangleStrip
                );
                let mut scratch_scanned = 0u64;
                let scanned = match stats {
                    Some((queries, scanned)) => {
                        *queries += 1;
                        scanned
                    }
                    None => &mut scratch_scanned,
                };
                match index_bounds(
                    &ib.buffer,
                    off as usize,
                    count as usize,
                    ib.size,
                    strip,
                    scanned,
                ) {
                    None => Ok(None),
                    Some((lo, hi)) => {
                        let (lo, hi) = (
                            lo as i64 + i64::from(base_vertex),
                            hi as i64 + i64::from(base_vertex),
                        );
                        if lo < 0 || hi < 0 {
                            return Err(oob("vertex buffer", 0));
                        }
                        Ok(Some((lo as u64, hi as u64)))
                    }
                }
            }
        }
    }

    /// Shared per-stage CB/SRV/sampler/UAV validation used by both [`Self::prepare`] and
    /// [`Self::can_prepare_cover`] so binding validation cannot drift (880 M1, RP2 L2).
    fn validate_stage_resources(
        &self,
        op: u16,
        state: &State,
        log_sub: bool,
        require_cached_gpu_zero: bool,
    ) -> Result<[u128; STAGES], ExecError> {
        let unbound = |what, slot: usize| ExecError::Unbound {
            op,
            what,
            slot: slot as u32,
        };
        let shaders = [Some(&state.vs), state.ps.as_ref()];
        let mut substitute = [0u128; STAGES];
        for (stage, sh) in shaders.iter().enumerate() {
            let Some(sh) = sh else { continue };
            for n in bits16(sh.cbuffers) {
                if let Cb::None = self.cbs[stage][n] {
                    return Err(unbound("constant buffer", n));
                }
            }
            if let Some(what) = sh.unsupported {
                return Err(ExecError::Unsupported { op, what });
            }
            // Slots read with nothing bound (D3D11 reads zeros) or bound to a view of
            // another type (Metal requires the declared type) get a zero texture of the
            // declared type for this draw instead of dropping it (a texture buffer: one
            // zero texel; a comparison slot: a zero depth texture; multisampled: 4 zero
            // samples).
            for &(n, ty) in &sh.texture_types {
                let n = n as usize;
                let ok = self.srvs[stage][n]
                    .as_ref()
                    .is_some_and(|t| t.texture_type() == ty);
                if ok {
                    continue;
                }
                let bit = 1u128 << n;
                let Some((z_ty, z_comp)) = zero_texture_kind(sh, n) else {
                    return Err(match &self.srvs[stage][n] {
                        None => unbound("texture", n),
                        Some(_) => ExecError::BadValue {
                            op,
                            what: "shader resource view type differs from the shader's",
                        },
                    });
                };
                if require_cached_gpu_zero {
                    // Reject uncached GPU-cleared zero textures (ZERO_DEPTH / D2Multisample)
                    // whose first-time GPU clear inside `prepare()` can time out (RP2 L2).
                    if self.zero_textures.timed_out {
                        return Err(unbound("texture", n));
                    }
                    if (z_comp == ZERO_DEPTH || z_ty == TextureType::D2Multisample)
                        && !self
                            .zero_textures
                            .cache
                            .iter()
                            .any(|(k, _)| *k == (z_ty, z_comp))
                    {
                        return Err(unbound("texture", n));
                    }
                }
                substitute[stage] |= bit;
                if log_sub {
                    // The first few, for diagnosis (a type mismatch is usually an app bug the
                    // D3D debug layer would report; an unbound slot is normal).
                    use std::sync::{Mutex, OnceLock};
                    static SEEN: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
                    let key = format!(
                        "stage {stage} t{n}: shader declares {ty:?}, bound {:?}",
                        self.srvs[stage][n]
                            .as_ref()
                            .map(|t| (t.texture_type(), t.format()))
                    );
                    if let Ok(mut s) = SEEN.get_or_init(|| Mutex::new(Vec::new())).lock()
                        && s.len() < 64
                        && !s.contains(&key)
                    {
                        eprintln!("vmmate-gpu: {key}: zero texture");
                        s.push(key);
                    }
                }
            }
            if let Some(n) =
                bits128(sh.textures & !self.srv_bound[stage] & !substitute[stage]).next()
            {
                return Err(unbound("texture", n));
            }
            // Comparison sampling: Metal compares only on depth textures, with a
            // comparison sampler state (a substituted slot gets a zero depth texture).
            for n in bits128(sh.depth_textures & !substitute[stage]) {
                if !self.srvs[stage][n]
                    .as_ref()
                    .is_some_and(|t| t.format().is_depth())
                {
                    note_non_depth(sh, n, self.srvs[stage][n].as_deref());
                    return Err(ExecError::BadValue {
                        op,
                        what: "comparison sampling of a non-depth texture",
                    });
                }
            }
            for n in bits16(sh.comparison_samplers) {
                if !self.samplers[stage][n]
                    .as_ref()
                    .is_some_and(|s| s.is_comparison())
                {
                    return Err(ExecError::BadValue {
                        op,
                        what: "comparison sampler slot without a comparison sampler",
                    });
                }
            }
        }
        if let Some(ps) = &state.ps {
            check_uavs(op, ps, &self.uavs)?;
        }
        Ok(substitute)
    }

    /// Read-only pre-check for G-COVER reusing [`Self::validate_ib_range`] and
    /// [`Self::validate_stage_resources`] from [`Self::prepare`] (880 M1, RP2 H5/L2).
    /// Also paired with a fail-safe post-open rollback in `Executor::draw` if `prepare()`
    /// still fails or returns `Ok(None)` after `open_pass()`.
    pub(crate) fn can_prepare_cover(
        &self,
        op: u16,
        (w, h): (u32, u32),
        range: Range,
        instances: (u32, u32),
        completed: u64,
    ) -> bool {
        let (Some(state), Some(pipe)) = (self.state.as_ref(), self.pipeline.as_ref()) else {
            return false;
        };
        if pipe.mesh.is_some() || pipe.tess.is_some() {
            return false;
        }
        if state.vs.writes_viewport {
            return false;
        }
        // Scissor must cover the entire render target (and therefore cannot be empty).
        if state.raster.scissor {
            let Some(r) = self.scissor.as_ref() else {
                return false;
            };
            if clamp_rect(r, w, h) != (0, 0, w, h) {
                return false;
            }
        }
        // Index buffer range check (shared with `prepare()`, plus external/in-flight check).
        let Ok(vertices) = self.validate_ib_range(op, state, range, None, Some(completed)) else {
            return false;
        };
        if vertices.is_none() {
            return false;
        }

        // Vertex buffers: every used slot must be bound, non-external, and strictly in-bounds.
        let (start_instance, instance_count) = instances;
        if instance_count == 0 {
            return false;
        }
        for s in bits16(pipe.used_slots) {
            let Some(vb) = self.vbs[s].as_ref() else {
                return false;
            };
            if vb.buffer.external {
                return false;
            }
            let last = if pipe.per_instance & (1 << s) != 0 {
                Some(
                    u64::from(start_instance)
                        + u64::from(instance_count - 1) / u64::from(pipe.rate[s].max(1)),
                )
            } else {
                vertices.map(|(_, last)| last)
            };
            let Some(end) = (match last {
                Some(last) => last
                    .checked_mul(u64::from(vb.stride))
                    .and_then(|n| u64::from(vb.offset).checked_add(n))
                    .and_then(|n| n.checked_add(u64::from(pipe.need[s]))),
                None => Some(u64::from(vb.offset)),
            }) else {
                return false;
            };
            if end > vb.end() {
                return false;
            }
            // Mirror `prepare()`'s stride-0 64 MiB copy cap so restride cannot error.
            if self.dynamic_strides && needs_restride(vb.stride) {
                let cnt = last.map_or(0, |l| l.saturating_add(1));
                let width = if vb.stride == 0 {
                    pipe.need[s]
                } else {
                    vb.stride
                };
                if restride_plan(vb.buffer.version(), vb.stride, vb.offset, cnt, width, 0).is_none()
                {
                    return false;
                }
            }
        }

        self.validate_stage_resources(op, state, false, true)
            .is_ok()
    }

    /// Validates everything the draw reads against what is bound, then sends the dirty
    /// bindings. `(w, h)`: the pass size (scissor clamp).
    #[allow(
        clippy::too_many_arguments,
        reason = "the draw's operands and pass state, each used once per draw; a struct would only be rebuilt per call"
    )]
    pub fn prepare(
        &mut self,
        e: &mut dyn Enc,
        op: u16,
        (w, h): (u32, u32),
        range: Range,
        has_depth: bool,
        dev: &Device,
        instances: (u32, u32),
        dummy: &Buffer,
    ) -> Result<Option<Primitive>, ExecError> {
        if std::mem::take(&mut self.force_prepare_fail_once) {
            return Err(ExecError::Unsupported {
                op,
                what: "test-injected prepare failure",
            });
        }
        let state = self.state.as_ref().ok_or(ExecError::NoState { op })?;
        let pipe = self.pipeline.as_ref().ok_or(ExecError::NoState { op })?;
        let unbound = |what, slot: usize| ExecError::Unbound {
            op,
            what,
            slot: slot as u32,
        };
        let oob = |what, slot: usize| ExecError::OutOfRange {
            op,
            what,
            slot: slot as u32,
        };

        // The vertex range the draw fetches (per-vertex slots); None = no vertices.
        let mut ib_queries = self.ib_bounds_queries;
        let mut ib_scanned = self.ib_indices_scanned;
        let vertices = self.validate_ib_range(
            op,
            state,
            range,
            Some((&mut ib_queries, &mut ib_scanned)),
            None,
        )?;
        self.ib_bounds_queries = ib_queries;
        self.ib_indices_scanned = ib_scanned;

        // Vertex buffers: every element the draw fetches must lie inside the buffer.
        let (start_instance, instance_count) = instances;
        for s in bits16(pipe.used_slots) {
            let vb = self.vbs[s].as_ref().ok_or(unbound("vertex buffer", s))?;
            let last = if pipe.per_instance & (1 << s) != 0 {
                Some(
                    u64::from(start_instance)
                        + u64::from(instance_count - 1) / u64::from(pipe.rate[s]),
                )
            } else {
                vertices.map(|(_, last)| last)
            };
            let end = match last {
                Some(last) => {
                    u64::from(vb.offset) + last * u64::from(vb.stride) + u64::from(pipe.need[s])
                }
                None => u64::from(vb.offset),
            };
            // Past the buffer's end D3D11 reads 0 (D3D11.3 functional spec 8.19.2: 0 in the
            // format's components, the defaults for the missing ones) and Metal's fetch is
            // unchecked: the slot draws from a zero-padded copy. Refused with the switch off,
            // with GPU writes pending (the CPU waits for those only for repacked slots:
            // `cpu_read_buffers`) and past MAX_RESTRIDE_BYTES.
            let short = end > vb.end();
            if short && (!self.robust_vertex || vb.buffer.last_gpu_write() > self.serials.1) {
                return Err(oob("vertex buffer", s));
            }
            // A stride Metal cannot fetch (not a multiple of 4, or 0): draw from a repacked
            // copy of the vertices this draw reads (built on the CPU; the executor made the
            // buffer's contents current: `cpu_read_buffers`). Rebuilt when the contents,
            // offset, stride, count or (stride 0) fetched bytes moved.
            if (self.dynamic_strides && needs_restride(vb.stride)) || short {
                if self.restride_arena
                    && !short
                    && vb.stride != 0
                    && let Some(last) = last
                    && let Some(first) = if pipe.per_instance & (1 << s) != 0 {
                        Some(instance_first(start_instance, pipe.rate[s]))
                    } else {
                        vertices.map(|(first, _)| first)
                    }
                    && let Some((buffer, offset, stride)) = arena_restride(
                        &mut self.arenas,
                        &mut self.restride_counts,
                        dev,
                        vb,
                        (first, last),
                        self.serials,
                    )
                    .map_err(|m| ExecError::Metal { op, msg: m })?
                {
                    let same = self.restrides[s]
                        .as_ref()
                        .is_some_and(|r| r.buffer.raw() == buffer.raw() && r.offset == offset);
                    if !same {
                        self.restrides[s] = Some(Restride {
                            src: Arc::downgrade(&vb.buffer),
                            key: (0, vb.stride, vb.offset, 0, vb.stride),
                            count: 0,
                            buffer,
                            stride,
                            offset,
                            cut: Vec::new(),
                            end: 0,
                        });
                        self.dirty_vbs |= 1 << s;
                    }
                    if self.restrided & (1 << s) == 0 {
                        self.restrided |= 1 << s;
                        self.dirty_vbs |= 1 << s;
                    }
                    continue;
                }
                let count = last.map_or(0, |l| l + 1);
                let width = if vb.stride == 0 {
                    pipe.need[s]
                } else {
                    vb.stride
                };
                let stride4 = width.next_multiple_of(4).max(4);
                if short
                    && vb.stride != 0
                    && count.saturating_mul(u64::from(stride4)) > MAX_RESTRIDE_BYTES
                {
                    return Err(oob("vertex buffer", s));
                }
                // stride 0 reads one element whatever the count: its copy is bounded here,
                // not by the buffer's size, and reused by draws of any smaller count
                // a stride-0 copy grows from the one it replaces only for the same element
                // (buffer, offset, width): another source starts from its own count
                let have = self.restrides[s]
                    .as_ref()
                    .filter(|r| {
                        same_stride0_element(r.key, vb.stride, vb.offset, width)
                            && std::ptr::eq(r.src.as_ptr(), Arc::as_ptr(&vb.buffer))
                    })
                    .map_or(0, |r| r.count);
                let Some((key, build)) = restride_plan(
                    vb.buffer.version(),
                    vb.stride,
                    vb.offset,
                    count,
                    width,
                    have,
                ) else {
                    return Err(ExecError::Unsupported {
                        op,
                        what: "stride-0 vertex buffer copy above 64 MiB",
                    });
                };
                // a short slot's copy also depends on the elements its end cuts (the layout)
                let spans: Vec<(u32, u32)> = if short {
                    state
                        .layout
                        .iter()
                        .flat_map(|l| &l.elements)
                        .filter(|e| e.slot == s as u32)
                        .map(|e| (e.offset, e.size))
                        .collect()
                } else {
                    Vec::new()
                };
                let fresh = self.restrides[s].as_ref().is_some_and(|r| {
                    restride_fresh(&r.src, r.key, r.count, &vb.buffer, key, count)
                        && !vb.buffer.external
                        && r.cut == spans
                        && r.end == vb.end()
                });
                if !fresh {
                    let len = end.min(vb.end()) as usize;
                    // SAFETY: a live shared-storage MTLBuffer of `len` bytes or more; its GPU
                    // writes completed (see above) and CPU writes happen on this thread.
                    let src =
                        unsafe { std::slice::from_raw_parts(vb.buffer.buffer.contents(), len) };
                    let mut bytes = restride(
                        src,
                        vb.offset as usize,
                        vb.stride as usize,
                        usize::try_from(build).map_err(|_| oob("vertex buffer", s))?,
                        width as usize,
                    );
                    if short {
                        robust_cut(
                            &mut bytes,
                            src.len(),
                            (vb.offset as usize, vb.stride as usize, stride4 as usize),
                            &spans,
                        );
                    }
                    let buffer = dev
                        .new_buffer_with_bytes(&bytes)
                        .map_err(|m| ExecError::Metal { op, msg: m })?;
                    self.restride_builds += 1;
                    let c = &mut self.restride_counts;
                    *match (short, self.restride_arena, vb.stride, last) {
                        (true, ..) => &mut c.oob,
                        (_, false, ..) => &mut c.per_draw_off,
                        (_, true, 0, _) => &mut c.per_draw_stride0,
                        (_, true, _, None) => &mut c.per_draw_no_range,
                        (_, true, _, Some(_)) => &mut c.per_draw_window,
                    } += 1;
                    if short && c.oob == 1 {
                        vmmate_gpucmd::diag::line(
                            "vmmate-gpu: ",
                            format_args!(
                                "a draw reads vertex buffer {s} past its end (elements 0..={} at stride {} from offset {}, readable up to byte {} of {}): drawn from a zero-padded copy (D3D11 zero reads; VMMATE_ROBUST_VERTEX=0 refuses; logged once)",
                                count.saturating_sub(1),
                                vb.stride,
                                vb.offset,
                                vb.end(),
                                vb.buffer.len
                            ),
                        );
                    }
                    self.restride_counts.copies += 1;
                    self.restride_counts.bytes += bytes.len() as u64;
                    self.restrides[s] = Some(Restride {
                        src: Arc::downgrade(&vb.buffer),
                        key,
                        count: build,
                        buffer,
                        stride: stride4,
                        offset: 0,
                        cut: spans,
                        end: vb.end(),
                    });
                    self.dirty_vbs |= 1 << s;
                }
                if self.restrided & (1 << s) == 0 {
                    self.restrided |= 1 << s;
                    self.dirty_vbs |= 1 << s;
                }
            } else if self.restrided & (1 << s) != 0 {
                self.restrided &= !(1 << s);
                self.dirty_vbs |= 1 << s;
            }
        }

        // Constant buffers and textures each shader stage reads (shared validation with G-COVER).
        let shaders = [Some(&state.vs), state.ps.as_ref()];
        let substitute = self.validate_stage_resources(op, state, true, false)?;

        // Send what changed.
        if self.dirty_dss {
            e.set_depth_stencil_state(if has_depth {
                &state.depth_stencil
            } else {
                &self.no_depth
            });
            self.dirty_dss = false;
        }
        if self.dirty_dynamic {
            e.set_stencil_reference(self.stencil_ref);
            e.set_blend_color(self.blend_factor);
            self.dirty_dynamic = false;
        }
        if !self.pipe_bound {
            e.set_pipeline(pipe);
            self.pipe_bound = true;
        }
        for s in bits16(self.dirty_vbs) {
            if self.restrided & (1 << s) != 0
                && let Some(r) = &self.restrides[s]
            {
                let stride = self.dynamic_strides.then_some(r.stride);
                e.set_vertex_buffer(s as u32, &r.buffer, r.offset as usize, stride);
            } else if let Some(vb) = &self.vbs[s] {
                let stride = self.dynamic_strides.then_some(vb.stride);
                e.set_vertex_buffer(s as u32, &vb.buffer.buffer, vb.offset as usize, stride);
            }
        }
        self.dirty_vbs = 0;
        let mut a8_conflict = false;
        for (stage, sh) in shaders.iter().enumerate() {
            // a record stage's buffer(TEXTURE_RECORD_SLOT) is its texture record (the shader
            // reads no cb13): cb13 stays dirty for the next shader that reads it
            let record = sh.is_some_and(|s| s.tex_record);
            let grown = sh.map_or(0, |s| {
                (0..CB_SLOTS)
                    .filter(|&n| s.cb_bytes[n] > self.cb_sent[stage][n])
                    .fold(0u16, |m, n| m | 1 << n)
            });
            // Dynamic CB ring slabs (`Ext::CbSlab`) can be mutated in place via
            // WRITE_NO_OVERWRITE without a new SetConstantBuffer command; if a slot holds a
            // padded copy of a slab slice, refresh the copy every draw. Non-slab external
            // buffers stay on the pre-change path.
            let external_padded = bits16(self.cb_padded[stage])
                .filter(|&n| {
                    n < CB_SLOTS
                        && matches!(&self.cbs[stage][n], Cb::Buffer(b, _, _) if b.is_cb_slab())
                })
                .fold(0u16, |m, n| m | 1 << n);
            let cb_send = if record {
                (self.dirty_cbs[stage] | grown | external_padded) & !(1 << 13)
            } else {
                self.dirty_cbs[stage] | grown | external_padded
            };
            for n in bits16(cb_send).filter(|n| *n < CB_SLOTS) {
                if n == 13 {
                    self.rec.valid[stage] = false;
                }
                let slot = CBUFFER_SLOT_BASE + n as u32;
                if !matches!(self.cbs[stage][n], Cb::None) {
                    self.cb_binds += 1;
                }
                // The shader reads its declared size unchecked: shorter data is padded
                // with zeros (inline when it fits setBytes' 4 KiB, else a padded copy).
                let need = sh.map_or(0, |s| s.cb_bytes[n] as usize);
                let vertex = stage == 0;
                self.cb_sent[stage][n] = match &self.cbs[stage][n] {
                    Cb::None => 0,
                    Cb::Buffer(b, off, size) => {
                        let (cap, _) = cb_bounds(b, *off, *size);
                        u32::try_from(cap.max(need as u64)).unwrap_or(u32::MAX)
                    }
                    Cb::Bytes => self.cb_bytes[stage][n].len().max(need) as u32,
                };
                match &self.cbs[stage][n] {
                    Cb::None => {
                        self.cb_padded[stage] &= !(1 << n);
                    }
                    Cb::Buffer(b, off, size) if cb_bounds(b, *off, *size).0 >= need as u64 => {
                        self.cb_padded[stage] &= !(1 << n);
                        if vertex {
                            e.set_vertex_buffer(slot, &b.buffer, *off as usize, None);
                        } else {
                            e.set_fragment_buffer(slot, &b.buffer, *off as usize);
                        }
                    }
                    Cb::Buffer(b, off, size) => {
                        // padded on the CPU: its updates are never blits from now on
                        b.mark_cpu_read();
                        self.cb_padded[stage] |= 1 << n;
                        let avail = b.len.saturating_sub(u64::from(*off));
                        let (_, data_len) = cb_bounds(b, *off, *size);
                        let data_len = data_len as usize;
                        // SAFETY: `off < b.len` (checked at SetConstantBuffer) and
                        // `data_len <= avail`. Raw pointer only (no `&[u8]` over producer slab
                        // memory where another thread may write a disjoint range).
                        let src_ptr = unsafe { b.buffer.contents().add(*off as usize) };
                        static SEEN: std::sync::atomic::AtomicU32 =
                            std::sync::atomic::AtomicU32::new(0);
                        if SEEN.fetch_add(1, Ordering::Relaxed) < 4 {
                            eprintln!(
                                "vmmate-gpu: constant buffer shorter than the shader's ({data_len} bytes from offset {off} of {}, {need} read): padded copy",
                                b.len
                            );
                        }
                        self.cb_pad_binds += 1;
                        self.cb_pad_bytes += need as u64;
                        if !(b.is_cb_slab() && *size > 0 && u64::from(*size) < avail) {
                            want_grow(&mut self.cb_grow, b, *off, need);
                        }
                        if need <= 4096 {
                            self.scratch.clear();
                            self.scratch.resize(need, 0);
                            let copy_len = data_len.min(need);
                            if copy_len > 0 {
                                // SAFETY: `src_ptr..src_ptr + copy_len` lies within `b.buffer`,
                                // `self.scratch` is disjoint and sized `need >= copy_len`.
                                unsafe {
                                    std::ptr::copy_nonoverlapping(
                                        src_ptr,
                                        self.scratch.as_mut_ptr(),
                                        copy_len,
                                    );
                                }
                            }
                            e.set_bytes(vertex, slot, &self.scratch);
                        } else {
                            let (encoding, completed) = self.serials;
                            // SAFETY: `src_ptr..src_ptr + data_len` lies within `b.buffer`,
                            // disjoint from the transient upload ring.
                            let (buf, ring_off) = unsafe {
                                self.ring.upload_padded_raw(
                                    dev, src_ptr, data_len, need, encoding, completed,
                                )
                            }
                            .map_err(|msg| ExecError::Metal { op, msg })?;
                            if vertex {
                                e.set_vertex_buffer(slot, &buf, ring_off, None);
                            } else {
                                e.set_fragment_buffer(slot, &buf, ring_off);
                            }
                        }
                    }
                    Cb::Bytes => {
                        self.cb_padded[stage] &= !(1 << n);
                        let v = &mut self.cb_bytes[stage][n];
                        if v.len() < need {
                            v.resize(need, 0);
                        }
                        let ring = (&mut self.ring, self.serials);
                        bind_bytes(e, dev, ring, vertex, slot, v, op)?;
                    }
                }
            }
            self.dirty_cbs[stage] &= !cb_send;
            if record {
                let sh = sh.ok_or(ExecError::NoState { op })?;
                let sent = Self::send_record(
                    &mut self.rec,
                    (&mut self.adapted, &mut self.zero_textures),
                    (&self.srvs[stage], self.encoders),
                    (e, op, dev),
                    stage,
                    sh,
                    substitute[stage],
                )?;
                if sent {
                    // (cb13 of a later shader must be sent again)
                    self.dirty_cbs[stage] |= 1 << 13;
                    self.records_sent += 1;
                    if substitute[stage] != 0 {
                        self.srv_substitutions += 1;
                    }
                }
            }
            // Only the slots the shader uses: texture(112-127) also holds the pixel
            // shader's typed UAVs (a bound but unused SRV t112+ must not replace them).
            // Unused dirty slots stay dirty until a shader uses them.
            // (a record stage reads no texture(n): its slots stay dirty for the next shader)
            let send =
                self.dirty_srvs[stage] & sh.filter(|s| !s.tex_record).map_or(0, |s| s.textures);
            for n in bits128(send) {
                if let Some(t) = &self.srvs[stage][n] {
                    e.set_texture(stage == 0, n as u32, t);
                }
            }
            self.dirty_srvs[stage] &= !send;
            if substitute[stage] != 0 && !record {
                let sh = sh.ok_or(ExecError::NoState { op })?;
                for n in bits128(substitute[stage]) {
                    let ty = sh
                        .texture_types
                        .iter()
                        .find(|(r, _)| *r as usize == n)
                        .map(|(_, t)| *t)
                        .ok_or(ExecError::NoState { op })?;
                    let t = Self::substitute(
                        (&mut self.adapted, &mut self.zero_textures),
                        op,
                        dev,
                        sh,
                        (n, ty),
                        self.srvs[stage][n].as_ref(),
                    )?;
                    e.set_texture(stage == 0, n as u32, &t);
                }
                // Re-send the real views at the next draw (they may fit its shader).
                self.dirty_srvs[stage] |= substitute[stage];
                self.srv_substitutions += 1;
            }
            // A8 border remap: twins where every texture the slot reads is an A8 view (the
            // pairs are looked at only while the stage has an A8 view and a twin bound); a slot
            // whose choice changed is sent again.
            let (twin, conflict) = match sh {
                Some(sh) if self.a8_srvs[stage] != 0 && self.twin_bound[stage] != 0 => {
                    // (a substituted slot reads a zero texture, not its A8 view)
                    let a8 = self.a8_srvs[stage] & !substitute[stage];
                    a8border::decide(&sh.sample_pairs, self.twin_bound[stage], a8)
                }
                _ => (0, false),
            };
            a8_conflict |= conflict;
            self.dirty_samplers[stage] |= twin ^ self.twins_sent[stage];
            // Slots the shader uses with nothing bound get D3D11's default sampler. Dirty
            // slots neither bound nor used stay dirty (sent once a shader uses them).
            let used = sh.map_or(0, |s| s.samplers);
            let send = self.dirty_samplers[stage] & (self.sampler_bound[stage] | used);
            for n in bits16(send) {
                let s = if twin & (1 << n) != 0 {
                    self.twins[stage][n].as_ref()
                } else {
                    None
                };
                let s = s
                    .or(self.samplers[stage][n].as_ref())
                    .unwrap_or(&self.default_sampler);
                e.set_sampler(stage == 0, n as u32, s);
            }
            self.dirty_samplers[stage] &= !send;
            self.twins_sent[stage] = self.twins_sent[stage] & !send | twin & send;
        }
        if a8_conflict {
            self.a8_border_conflicts += 1;
        }
        // SRV buffers of the pixel shader: sent with the UAVs (a shader change sets
        // dirty_uavs) or when their SRV slots changed
        let srv_buffer_bits = state.ps.as_ref().map_or(0u128, |p| {
            p.srv_buffers.iter().fold(0, |m, &(n, _)| m | 1u128 << n)
        });
        // (a shader change sets dirty_uavs, so changes before it need no tracking)
        if self.srv_changed[1] & srv_buffer_bits != 0 {
            self.dirty_uavs = true;
        }
        self.srv_changed = [0; STAGES];
        if self.dirty_uavs {
            if let Some(ps) = state
                .ps
                .as_ref()
                .filter(|p| !p.uavs.is_empty() || !p.srv_buffers.is_empty())
            {
                for &(n, slot) in &ps.srv_buffers {
                    match srv_buffer(&self.srvs[1], n) {
                        Some((b, off, _)) => e.set_fragment_buffer(u32::from(slot), b, off),
                        None => e.set_fragment_buffer(u32::from(slot), dummy, 0),
                    }
                }
                for &(n, kind) in &ps.uavs {
                    let u = self.uavs[n as usize].as_ref();
                    match kind {
                        UavSlotKind::Words => {
                            let slot = UAV_BUFFER_SLOT_BASE + u32::from(n);
                            match u.and_then(|u| u.words.as_ref()) {
                                Some((b, off, _)) => {
                                    e.set_fragment_buffer(slot, &b.buffer, *off as usize);
                                    // declared written, as the typed UAVs below (the
                                    // buffer binding keeps it alive, a recording too)
                                    // MTLRenderStageFragment
                                    e.use_resources(&[b.buffer.raw()], true, 2);
                                }
                                None => e.set_fragment_buffer(slot, dummy, 0),
                            }
                        }
                        UavSlotKind::Typed(ty, _) => {
                            // checked bound above; a view of an adaptable type is re-typed
                            if let Some(t) = u.and_then(|u| u.texture.as_ref()) {
                                let slot = uav_texture_slot(n);
                                match (t.texture_type() != ty)
                                    .then(|| adapt_view(&mut self.adapted, t, ty))
                                    .flatten()
                                {
                                    Some(v) => e.set_texture(false, slot, &v),
                                    None => e.set_texture(false, slot, t),
                                }
                                // Declared written for the fragment stage: Metal's own
                                // tracking of a texture the fragment function writes
                                // (atomics measured) did not order a later blit after
                                // the draw, even from the next command buffer (Wine
                                // d3d11.c:17441 read 0 or 400 of 500).
                                // Once per bind: the encoder keeps it;
                                // a recording keeps the `Arc`s (`use_textures`).
                                let parent = u.and_then(|u| u.parent.as_ref());
                                let ts = [t.clone(), parent.unwrap_or(t).clone()];
                                // MTLRenderStageFragment
                                e.use_textures(&ts[..1 + usize::from(parent.is_some())], true, 2);
                            }
                        }
                    }
                }
                for n in (0..8u8).filter(|n| ps.uav_counters & (1 << n) != 0) {
                    let slot = UAV_COUNTER_SLOT_BASE + u32::from(n);
                    match self.uavs[n as usize]
                        .as_ref()
                        .and_then(|u| u.counter.as_ref())
                    {
                        Some(c) => e.set_fragment_buffer(slot, &c.buf.buffer, c.offset as usize),
                        None => e.set_fragment_buffer(slot, dummy, counter_scratch(n)),
                    }
                }
                if ps.uav_sizes {
                    let sizes = buffer_sizes(&self.uavs, &ps.srv_buffers, &self.srvs[1]);
                    e.set_bytes(false, UAV_SIZES_SLOT, &sizes);
                }
            }
            self.dirty_uavs = false;
        }
        if self.dirty_view {
            // D3D: with ScissorEnable, no rect set means an empty scissor (nothing
            // drawn); Metal rejects empty scissor rects, so such draws are skipped.
            let rect = |r: Option<&Rect>| match (r, state.raster.scissor) {
                (Some(r), true) => clamp_rect(r, w, h),
                (None, true) => (0, 0, 0, 0),
                (_, false) => (0, 0, w, h),
            };
            let (x, y, sw, sh) = rect(self.scissor.as_ref());
            let several = !self.viewports_more.is_empty() && state.vs.writes_viewport;
            if let (Some(v0), true) = (&self.viewport, several) {
                // Several viewports, for a vertex shader that picks one: a scissor each.
                // Metal takes no empty rect, so an empty one keeps a single pixel (a named
                // gap, docs/designs/d3d12-raster.md).
                let mut vs = [[0f32; 6]; 16];
                let mut rs = [(0u32, 0u32, 0u32, 0u32); 16];
                let n = 1 + self.viewports_more.len().min(15);
                for (i, v) in std::iter::once(v0)
                    .chain(&self.viewports_more)
                    .take(n)
                    .enumerate()
                {
                    vs[i] = [v.x, v.y, v.width, v.height, v.min_depth, v.max_depth];
                    rs[i] = match i {
                        0 => (x, y, sw, sh),
                        i => rect(self.scissors_more.get(i - 1)),
                    };
                }
                let empty = |r: &(u32, u32, u32, u32)| r.2 == 0 || r.3 == 0;
                self.scissor_empty = rs[..n].iter().all(empty);
                if !self.scissor_empty {
                    for r in rs[..n].iter_mut().filter(|r| empty(r)) {
                        *r = (0, 0, 1, 1);
                    }
                    e.set_viewports(&vs[..n], &rs[..n]);
                }
            } else {
                match &self.viewport {
                    Some(v) => {
                        e.set_viewport([v.x, v.y, v.width, v.height, v.min_depth, v.max_depth])
                    }
                    None => e.set_viewport([0.0, 0.0, w as f32, h as f32, 0.0, 1.0]),
                }
                self.scissor_empty = sw == 0 || sh == 0;
                if !self.scissor_empty {
                    e.set_scissor((x, y, sw, sh));
                }
            }
            // without a depth attachment the test is off in D3D12; Metal leaves that case
            // undefined, so the full range goes out
            if self.depth_bounds != (0.0, 1.0) || self.depth_bounds_sent {
                let (min, max) = if has_depth {
                    self.depth_bounds
                } else {
                    (0.0, 1.0)
                };
                e.set_depth_bounds(min, max);
                self.depth_bounds_sent = (min, max) != (0.0, 1.0);
            }
            e.set_raster(&state.raster);
            self.dirty_view = false;
        }
        // D3D streams before the scissor test: an empty scissor (D3D12's scissor test is always
        // on; the SO probes set no rect) drops a stream-output draw's rasterization only
        // (`SoDraw::cull`, `prepare_so` / `prepare_so12`), never its stream output.
        Ok((!self.scissor_empty || self.so.is_some()).then_some(state.primitive))
    }
}

impl Bindings {
    /// A geometry shader draw, after [`Bindings::prepare`] (which validated the vertex
    /// buffers and bound the pixel stage): binds the object stage (the vertex shader's
    /// resources, the vertex and index buffers, the draw constants) and the mesh stage
    /// (the geometry shader's resources). Object and mesh bindings are separate Metal
    /// tables, so normal draws are unaffected; they are re-sent on every such draw.
    /// `dummy` fills the object function's index buffer slot on non-indexed draws: the
    /// function never reads it then (`index_size` 0), but Metal's API validation requires
    /// every declared buffer argument to be bound.
    #[allow(
        clippy::too_many_arguments,
        reason = "the mesh draw's operands and buffers, each used once per draw"
    )]
    pub fn prepare_mesh(
        &mut self,
        e: &mut dyn Enc,
        op: u16,
        range: Range,
        instances: (u32, u32),
        dev: &Device,
        m: &MeshDraw,
        dummy: &Buffer,
    ) -> Result<u32, ExecError> {
        use vmmate_dxbc::msl::gs::{DRAW_SLOT, GsDraw};
        let state = self.state.as_ref().ok_or(ExecError::NoState { op })?;
        let pipe = self.pipeline.as_ref().ok_or(ExecError::NoState { op })?;
        let gs = self.gs.clone();
        if gs.is_none() && self.so.is_none() {
            return Err(ExecError::NoState { op });
        }
        let vs = state.vs.clone();
        let mut cut = false;
        let mut d = GsDraw {
            instances: instances.1,
            start_instance: instances.0,
            ..Default::default()
        };
        for s in bits16(pipe.used_slots) {
            let vb = self.vbs[s].as_ref().ok_or(ExecError::Unbound {
                op,
                what: "vertex buffer",
                slot: s as u32,
            })?;
            e.set_mesh_stage_buffer(
                MeshStage::Object,
                s as u32,
                &vb.buffer.buffer,
                vb.offset as usize,
            );
            d.strides[s] = vb.stride;
            // the object function bounds every fetch by this (robust input assembly)
            d.vb_bytes[s] = clamp_u32(vb.end().saturating_sub(u64::from(vb.offset)));
        }
        match range {
            Range::Vertices { start, count } => {
                e.set_mesh_stage_buffer(MeshStage::Object, m.index_slot, dummy, 0);
                d.prims = m.topology.primitives(count);
                d.start_vertex = start;
            }
            Range::Indexed {
                start,
                count,
                base_vertex,
            } => {
                let ib = self.ib.as_ref().ok_or(ExecError::Unbound {
                    op,
                    what: "index buffer",
                    slot: 0,
                })?;
                e.set_mesh_stage_buffer(MeshStage::Object, m.index_slot, &ib.buffer.buffer, 0);
                d.prims = m.topology.primitives(count);
                d.index_size = ib.size;
                d.index_offset = ib.offset.saturating_add(start.saturating_mul(ib.size));
                d.ib_bytes = clamp_u32(ib.buffer.len);
                use vmmate_dxbc::msl::gs::InputTopology as T;
                if matches!(
                    m.topology,
                    T::LineStrip | T::TriangleStrip | T::LineStripAdj
                ) {
                    d.restart = if ib.size == 2 { 0xffff } else { u32::MAX };
                    // [`Bindings::prepare`] checked the range and made the contents current
                    let off = u64::from(d.index_offset);
                    let bytes = u64::from(count) * u64::from(ib.size);
                    let cuts = if off
                        .checked_add(bytes)
                        .is_some_and(|end| end <= ib.buffer.len)
                    {
                        strip_cuts(&ib.buffer, off as usize, count as usize, ib.size)
                    } else {
                        Vec::new()
                    };
                    cut = !cuts.is_empty();
                    if cut && m.topology == T::TriangleStrip {
                        // the draw's own indices followed by its cut table (parity lookups
                        // by binary search): read in place at offset 0
                        let n = bytes as usize;
                        // SAFETY: as in index_bounds: `off + n <= len` checked above, the
                        // buffer's GPU writes completed (prepare), CPU writes are on this thread.
                        let src = unsafe {
                            std::slice::from_raw_parts(
                                ib.buffer.buffer.contents().add(off as usize),
                                n,
                            )
                        };
                        let at = n.div_ceil(4);
                        let mut data = Vec::with_capacity(at * 4 + cuts.len() * 4);
                        data.extend_from_slice(src);
                        data.resize(at * 4, 0);
                        for c in &cuts {
                            data.extend_from_slice(&c.to_le_bytes());
                        }
                        if data.len() <= 4096 {
                            e.set_mesh_stage_bytes(MeshStage::Object, m.index_slot, &data);
                        } else if self.upload_ring {
                            let (encoding, completed) = self.serials;
                            let (b, off) = self
                                .ring
                                .upload_aligned(
                                    dev,
                                    &data,
                                    crate::ring::DATA_ALIGN,
                                    encoding,
                                    completed,
                                )
                                .map_err(|msg| ExecError::Metal { op, msg })?;
                            e.set_mesh_stage_buffer(MeshStage::Object, m.index_slot, &b, off);
                        } else {
                            // the command buffer retains it until it completes
                            let b = dev
                                .new_buffer_with_bytes(&data)
                                .map_err(|msg| ExecError::Metal { op, msg })?;
                            e.set_mesh_stage_buffer(MeshStage::Object, m.index_slot, &b, 0);
                        }
                        d.index_offset = 0;
                        d.ib_bytes = clamp_u32(bytes);
                        d.cuts = clamp_u32(cuts.len() as u64);
                        d.cuts_at = clamp_u32(at as u64);
                    }
                }
                d.base_vertex = base_vertex;
            }
        }
        e.set_mesh_stage_bytes(MeshStage::Object, DRAW_SLOT, &d.to_bytes());
        self.mesh_cut = cut;
        self.bind_stage(e, op, dev, MeshStage::Object, 0, &vs)?;
        if let Some(gs) = &gs {
            self.bind_stage(e, op, dev, MeshStage::Mesh, GS_STAGE, gs)?;
        }
        Ok(d.prims)
    }

    /// Stream output of a mesh draw (after [`Bindings::prepare_mesh`], when a
    /// stream-output object is bound): the targets, their counters and the draw's
    /// [`SoDraw`](vmmate_dxbc::msl::gs::SoDraw) to the mesh stage. With a fixed output
    /// per invocation and every target's filled size known, the draw places each
    /// primitive (D3D's order, overflow cut at the first primitive that does not fit in
    /// every target) and the filled sizes advance here; otherwise invocations append
    /// through the targets' GPU counters. `prims` per instance; `serial`: the command
    /// buffer's.
    #[allow(
        clippy::too_many_arguments,
        reason = "the stream-output draw's operands and buffers, each used once per draw"
    )]
    pub fn prepare_so(
        &mut self,
        e: &mut dyn Enc,
        op: u16,
        dev: &Device,
        (dummy, stats): (&Buffer, &Buffer),
        prims: u32,
        instances: u32,
        topology: vmmate_dxbc::msl::gs::InputTopology,
        serial: u64,
    ) -> Result<(), ExecError> {
        use vmmate_dxbc::msl::gs::{
            SO_COUNTER_SLOT, SO_DRAW_SLOT, SO_STATS_SLOT, SO_TARGET_SLOT, SoDraw,
        };
        let Some(so) = self.so.clone() else {
            return Ok(());
        };
        let vpp = u64::from(so.vertices_per_primitive(topology));
        let mut used = 0u32;
        for b in so.layout.slots() {
            used |= 1 << b;
        }
        let bound = |b: usize| -> Option<&Arc<Buf>> {
            (used & (1 << b) != 0)
                .then(|| self.so_targets[b].as_ref())
                .flatten()
        };
        let known =
            (0..4).all(|b| bound(b).is_none_or(|t| t.so.lock().is_ok_and(|f| f.bytes.is_some())));
        // a declared slot with no buffer counts as full: nothing is written to any target
        let all_bound = (0..4).all(|b| used & (1 << b) == 0 || self.so_targets[b].is_some());
        let mut d = SoDraw {
            cull: u32::from(self.scissor_empty),
            ..SoDraw::default()
        };
        let metal = |msg| ExecError::Metal { op, msg };
        match so.fixed.filter(|_| known && !self.mesh_cut) {
            Some(fixed) => {
                let total = u64::from(prims)
                    * u64::from(instances)
                    * u64::from(so.instances)
                    * u64::from(fixed);
                let mut limit = total;
                for b in 0..4 {
                    if let Some(t) = bound(b) {
                        let filled = t.so.lock().ok().and_then(|f| f.bytes).unwrap_or(0);
                        let per = u64::from(so.layout.strides[b]) * vpp;
                        let room = t.len.saturating_sub(u64::from(filled));
                        if let Some(cap) = room.checked_div(per) {
                            limit = limit.min(cap);
                        }
                    }
                }
                // a geometry shader that outputs nothing: nothing to place
                d.fixed = fixed.max(1);
                d.limit = if fixed == 0 || !all_bound {
                    0
                } else {
                    limit.min(u64::from(u32::MAX)) as u32
                };
                for b in 0..4 {
                    if let Some(t) = bound(b)
                        && let Ok(mut f) = t.so.lock()
                    {
                        let filled = f.bytes.unwrap_or(0);
                        d.base[b] = filled;
                        d.size[b] = t.len.min(u64::from(u32::MAX)) as u32;
                        let per = u64::from(so.layout.strides[b]) * vpp;
                        let end = u64::from(filled) + u64::from(d.limit) * per;
                        f.bytes = Some(end.min(u64::from(u32::MAX)) as u32);
                    }
                }
            }
            None => {
                // the lead target's counter reserves the places; with several targets
                // their filled sizes are known here (`Executor::so_starts`) and go to
                // the shader as the draw's starting points
                let targets: Vec<usize> = (0..4).filter(|&b| bound(b).is_some()).collect();
                d.lead = targets
                    .first()
                    .filter(|_| all_bound)
                    .map_or(0, |&b| b as u32 + 1);
                d.multi = u32::from(targets.len() > 1);
                for &b in &targets {
                    if let Some(t) = bound(b)
                        && let Ok(mut f) = t.so.lock()
                    {
                        if let Some(start) = f.bytes {
                            let start = u64::from(start).min(t.len).min(1 << 31) as u32;
                            d.base[b] = start;
                            let mut init = [0u8; 16];
                            init[..4].copy_from_slice(&start.to_le_bytes());
                            f.counter = Some(dev.new_buffer_with_bytes(&init).map_err(metal)?);
                        }
                        f.bytes = None;
                        // 2 GiB at most: the 32-bit counter, which reservations may push
                        // past the size before pulling it back, never wraps
                        d.size[b] = t.len.min(1 << 31) as u32;
                    }
                }
            }
        }
        for b in 0..4u32 {
            if used & (1 << b) == 0 {
                continue;
            }
            match bound(b as usize) {
                Some(t) => {
                    e.set_mesh_stage_buffer(MeshStage::Mesh, SO_TARGET_SLOT + b, &t.buffer, 0);
                    let f = t.so.lock().ok();
                    match f.as_ref().and_then(|f| f.counter.as_ref()) {
                        Some(c) => {
                            e.set_mesh_stage_buffer(MeshStage::Mesh, SO_COUNTER_SLOT + b, c, 0)
                        }
                        None => e.set_mesh_stage_buffer(
                            MeshStage::Mesh,
                            SO_COUNTER_SLOT + b,
                            dummy,
                            SO_COUNTER_SCRATCH + 4 * b as usize,
                        ),
                    }
                    t.gpu_writes(serial);
                }
                None => {
                    // no target: its size in the draw constants is 0 (nothing is written
                    // there); its counter is a scratch word, never the zeros
                    e.set_mesh_stage_buffer(MeshStage::Mesh, SO_TARGET_SLOT + b, dummy, 0);
                    e.set_mesh_stage_buffer(
                        MeshStage::Mesh,
                        SO_COUNTER_SLOT + b,
                        dummy,
                        SO_COUNTER_SCRATCH + 4 * b as usize,
                    );
                }
            }
        }
        e.set_mesh_stage_bytes(MeshStage::Mesh, SO_DRAW_SLOT, &d.to_bytes());
        e.set_mesh_stage_buffer(MeshStage::Mesh, SO_STATS_SLOT, stats, 0);
        // later draws in this encoder may read what was written (vertex buffers)
        self.ps_wrote = true;
        Ok(())
    }

    /// Every constant buffer, texture and sampler `sh` reads, from binding table `table`,
    /// to the object or mesh stage (the same rules as [`Bindings::prepare`]: short
    /// constant buffers padded, unbound or mismatched texture slots read zeros, unbound
    /// samplers get the default sampler).
    fn bind_stage(
        &mut self,
        e: &mut dyn Enc,
        op: u16,
        dev: &Device,
        stage: MeshStage,
        table: usize,
        sh: &Shader,
    ) -> Result<(), ExecError> {
        for b in self.stage_bindings(op, dev, table, sh)? {
            match b {
                StageBinding::Buffer(slot, buf, off) => {
                    e.set_mesh_stage_buffer(stage, slot, &buf, off)
                }
                StageBinding::Bytes(slot, data) => e.set_mesh_stage_bytes(stage, slot, &data),
                StageBinding::Texture(slot, t) => e.set_mesh_stage_texture(stage, slot, &t),
                StageBinding::Sampler(slot, sm) => e.set_mesh_stage_sampler(stage, slot, &sm),
            }
        }
        Ok(())
    }

    /// A D3D12 mesh draw (`mesh12`), after [`Bindings::prepare`] (the pixel stage and the
    /// fixed-function state): the mesh shader (the state's vertex shader) gets the vertex
    /// table, the amplification shader the geometry table, as the producer binds them. Re-sent
    /// on every such draw, as geometry shader draws are.
    pub(crate) fn prepare_mesh12(
        &mut self,
        e: &mut dyn Enc,
        op: u16,
        dev: &Device,
        amp: Option<&Shader>,
    ) -> Result<(), ExecError> {
        let ms = self
            .state
            .as_ref()
            .ok_or(ExecError::NoState { op })?
            .vs
            .clone();
        self.bind_stage(e, op, dev, MeshStage::Mesh, 0, &ms)?;
        if let Some(a) = amp {
            self.bind_stage(e, op, dev, MeshStage::Object, GS_STAGE, a)?;
        }
        Ok(())
    }

    /// A stage's constant buffers, textures and samplers from binding table `table`, as
    /// `sh` declares them (the encoder side applies them: mesh stages, the vertex stage of
    /// a domain shader, the compute encoder of a tessellation pre-pass).
    pub(crate) fn stage_bindings(
        &mut self,
        op: u16,
        dev: &Device,
        table: usize,
        sh: &Shader,
    ) -> Result<Vec<StageBinding>, ExecError> {
        let mut out = Vec::new();
        if let Some(what) = sh.unsupported {
            return Err(ExecError::Unsupported { op, what });
        }
        for n in bits16(sh.cbuffers).filter(|n| *n < CB_SLOTS) {
            let slot = CBUFFER_SLOT_BASE + n as u32;
            let need = sh.cb_bytes[n] as usize;
            let bytes: Option<&[u8]> = match &self.cbs[table][n] {
                Cb::None => {
                    return Err(ExecError::Unbound {
                        op,
                        what: "constant buffer",
                        slot: n as u32,
                    });
                }
                Cb::Buffer(b, off, size) if cb_bounds(b, *off, *size).0 >= need as u64 => {
                    out.push(StageBinding::Buffer(slot, b.buffer.clone(), *off as usize));
                    None
                }
                Cb::Buffer(b, off, size) => {
                    // padded on the CPU: its updates are never blits from now on
                    b.mark_cpu_read();
                    let avail = b.len.saturating_sub(u64::from(*off));
                    let (_, data_len) = cb_bounds(b, *off, *size);
                    let data_len = data_len as usize;
                    // SAFETY: `off < b.len` and `data_len <= avail`. Raw pointer only (no
                    // `&[u8]` over producer slab memory).
                    let src_ptr = unsafe { b.buffer.contents().add(*off as usize) };
                    self.cb_pad_binds += 1;
                    self.cb_pad_bytes += need as u64;
                    if !(b.is_cb_slab() && *size > 0 && u64::from(*size) < avail) {
                        want_grow(&mut self.cb_grow, b, *off, need);
                    }
                    if need > 4096 && self.upload_ring {
                        let (encoding, completed) = self.serials;
                        // SAFETY: `src_ptr..src_ptr + data_len` lies within `b.buffer`, disjoint
                        // from the transient upload ring.
                        let (buf, ring_off) = unsafe {
                            self.ring.upload_padded_raw(
                                dev, src_ptr, data_len, need, encoding, completed,
                            )
                        }
                        .map_err(|msg| ExecError::Metal { op, msg })?;
                        out.push(StageBinding::Buffer(slot, buf, ring_off));
                        None
                    } else {
                        self.scratch.clear();
                        self.scratch.resize(need, 0);
                        let copy_len = data_len.min(need);
                        if copy_len > 0 {
                            // SAFETY: `src_ptr..src_ptr + copy_len` lies within `b.buffer`,
                            // `self.scratch` is disjoint and sized `need >= copy_len`.
                            unsafe {
                                std::ptr::copy_nonoverlapping(
                                    src_ptr,
                                    self.scratch.as_mut_ptr(),
                                    copy_len,
                                );
                            }
                        }
                        Some(&self.scratch)
                    }
                }
                Cb::Bytes => {
                    let v = &mut self.cb_bytes[table][n];
                    if v.len() < need {
                        v.resize(need, 0);
                    }
                    Some(v)
                }
            };
            if let Some(bytes) = bytes {
                if bytes.len() <= 4096 {
                    out.push(StageBinding::Bytes(slot, bytes.to_vec()));
                } else if self.upload_ring {
                    let (encoding, completed) = self.serials;
                    let (b, off) = self
                        .ring
                        .upload(dev, bytes, encoding, completed)
                        .map_err(|msg| ExecError::Metal { op, msg })?;
                    out.push(StageBinding::Buffer(slot, b, off));
                } else {
                    let b = dev
                        .new_buffer_with_bytes(bytes)
                        .map_err(|msg| ExecError::Metal { op, msg })?;
                    out.push(StageBinding::Buffer(slot, b, 0));
                }
            }
        }
        for &(n, ty) in &sh.texture_types {
            let i = n as usize;
            let bound = self.srvs[table][i].clone();
            let t = match bound {
                Some(t) if t.texture_type() == ty => t,
                other => {
                    let adapted = other
                        .as_ref()
                        .and_then(|t| adapt_view(&mut self.adapted, t, ty));
                    match adapted {
                        Some(t) => t,
                        None => {
                            let kind = zero_texture_kind(sh, i).ok_or(ExecError::Unbound {
                                op,
                                what: "texture",
                                slot: i as u32,
                            })?;
                            Self::zero_texture(&mut self.zero_textures, dev, kind)
                                .map_err(|msg| ExecError::Metal { op, msg })?
                        }
                    }
                }
            };
            out.push(StageBinding::Texture(u32::from(n), t));
        }
        for n in bits16(sh.samplers) {
            let s = self.samplers[table][n]
                .as_ref()
                .unwrap_or(&self.default_sampler);
            out.push(StageBinding::Sampler(n as u32, s.clone()));
        }
        Ok(out)
    }
}

impl Bindings {
    /// The texture record of `stage` (0 vertex, 1 pixel) for `sh` (`Shader::tex_record`),
    /// sent when it may differ from the one the stage's buffer(TEXTURE_RECORD_SLOT) holds:
    /// one `MTLResourceID` per entry of `sh.texture_types`, in order, each the bound view
    /// (validated by `prepare`: its type is the declared one) or, for slots in
    /// `substitute`, the zero or re-typed view `prepare` would bind. Textures not yet
    /// declared in this render encoder are declared first (`Enc::use_textures`): resident,
    /// hazard-tracked against earlier encoders, retained until the command buffer
    /// completes. Every id comes from a live texture the executor owns; the app chooses
    /// only register numbers, which the translator bounded (< 128).
    /// Whether a record was sent.
    fn send_record(
        rec: &mut TexRecords,
        (adapted, zero_textures): (&mut Adapted, &mut ZeroTextures),
        (srvs, encoders): (&[Option<Arc<Texture>>; SRV_SLOTS], u64),
        (e, op, dev): (&mut dyn Enc, u16, &Device),
        stage: usize,
        sh: &Shader,
        substitute: u128,
    ) -> Result<bool, ExecError> {
        if stage > 1 {
            return Err(ExecError::NoState { op });
        }
        if rec.valid[stage] && rec.changed[stage] & sh.textures == 0 && substitute == 0 {
            return Ok(false);
        }
        if rec.epoch != encoders {
            rec.declared.clear();
            rec.epoch = encoders;
        }
        let mut bytes = std::mem::take(&mut rec.bytes);
        let mut fresh = std::mem::take(&mut rec.fresh);
        bytes.clear();
        fresh.clear();
        let mut out = Ok(());
        let memo = &mut rec.ids[stage];
        for (k, &(n, ty)) in sh.texture_types.iter().enumerate() {
            let i = n as usize;
            // (registers are < SRV_SLOTS: the translators bound them; never indexed past)
            let bound = srvs.get(i).and_then(Option::as_ref);
            let owned;
            let t = if substitute & 1u128.checked_shl(u32::from(n)).unwrap_or(0) != 0 {
                match Self::substitute((adapted, zero_textures), op, dev, sh, (i, ty), bound) {
                    Ok(t) => {
                        owned = t;
                        &owned
                    }
                    Err(err) => {
                        out = Err(err);
                        break;
                    }
                }
            } else {
                match bound {
                    Some(t) => t,
                    None => {
                        out = Err(ExecError::Unbound {
                            op,
                            what: "texture",
                            slot: u32::from(n),
                        });
                        break;
                    }
                }
            };
            // the id of the texture this entry held last time (a Weak keeps the allocation,
            // so an equal address is the same texture, never a new one at a reused address)
            let id = match memo.get(k) {
                Some((w, id)) if std::ptr::eq(w.as_ptr(), Arc::as_ptr(t)) => *id,
                _ => {
                    let id = t.gpu_resource_id();
                    let m = (Arc::downgrade(t), id);
                    match memo.get_mut(k) {
                        Some(slot) => *slot = m,
                        None => memo.push(m),
                    }
                    id
                }
            };
            bytes.extend_from_slice(&id.to_le_bytes());
            debug_assert!(t.raw() as usize & 1 == 0, "object pointers are aligned");
            if rec.declared.insert(t.raw() as usize | stage) {
                fresh.push(t.clone());
            }
        }
        if out.is_ok() {
            // declared for the record's own stage (MTLRenderStageVertex 1, Fragment 2): Metal
            // applies hazard tracking at that stage (G1's engine waits at the same stage), so a
            // fragment-only read does not make the next pass's vertex stage wait for the texture's
            // writer
            if !fresh.is_empty() {
                let stages = if Self::record_stage() { 1 << stage } else { 3 };
                e.use_textures(&fresh, false, stages);
                rec.declares += fresh.len() as u64;
            }
            e.set_bytes(stage == 0, TEXTURE_RECORD_SLOT, &bytes);
            rec.valid[stage] = true;
            rec.changed[stage] = 0;
        } else {
            // a texture failed to resolve after declaring some: the set no longer says
            // what was declared for certain, so start over at the next record
            for t in &fresh {
                rec.declared.remove(&(t.raw() as usize | stage));
            }
        }
        fresh.clear();
        rec.bytes = bytes;
        rec.fresh = fresh;
        out.map(|()| true)
    }
}

impl Bindings {
    /// Textures declared for texture records so far.
    pub fn record_declares(&self) -> u64 {
        self.rec.declares
    }
}

/// One binding of [`Bindings::stage_bindings`].
pub(crate) enum StageBinding {
    Buffer(u32, Buffer, usize),
    Bytes(u32, Vec<u8>),
    Texture(u32, Arc<Texture>),
    Sampler(u32, Arc<Sampler>),
}

/// Points UAV bindings that use texture `old` at `new` (a texture recreated with
/// pixel-format-view usage); true if any changed.
pub fn replace_uav_textures(
    uavs: &mut [Option<UavBind>; UAV_SLOTS],
    old: &Arc<Texture>,
    new: &Arc<Texture>,
) -> bool {
    let mut changed = false;
    for u in uavs.iter_mut().flatten() {
        if u.texture.as_ref().is_some_and(|t| Arc::ptr_eq(t, old)) {
            u.texture = Some(new.clone());
            changed = true;
        }
        if u.parent.as_ref().is_some_and(|t| Arc::ptr_eq(t, old)) {
            u.parent = Some(new.clone());
            changed = true;
        }
    }
    changed
}

/// (min, max) index of `count` indices of `size` bytes at byte `off` of `b`, skipping the
/// primitive-restart value for strips (Metal always restarts strips at all-ones). None if no
/// index fetches a vertex or the range is empty, overflows, or exceeds `b.len`.
///
/// Each index is scanned at most once per contents version of `b` ([`IndexSummary`]);
/// producer memory changes without a version bump and is scanned at every draw, as are
/// offsets that are not a multiple of `size` and everything with `VMMATE_IB_SUMMARY=0`.
pub(crate) fn index_bounds(
    b: &Buf,
    off: usize,
    count: usize,
    size: u32,
    strip: bool,
    scanned: &mut u64,
) -> Option<(u32, u32)> {
    if count == 0 || size == 0 {
        return None;
    }
    let byte_len = count.checked_mul(size as usize)?;
    let end = off.checked_add(byte_len)?;
    if end as u64 > b.len {
        return None;
    }
    // SAFETY: `b.buffer` is a live shared-storage MTLBuffer of at least `b.len` bytes (its
    // contents pointer is valid while `b` lives), and `off + count * size <= b.len` was
    // checked above with checked arithmetic (with `count > 0` and `size > 0`). GPU writes
    // (UAVs, ordered uploads) to the index buffer have completed (the draw waits for them
    // first: `Executor::cpu_current`) and later GPU work that could write it is not committed
    // yet; CPU writes (UpdateSubresource) happen on this thread, so nothing mutates the bytes
    // during the read.
    let bytes = unsafe { std::slice::from_raw_parts(b.buffer.contents().add(off), byte_len) };
    let summary = (!b.external && off.is_multiple_of(size as usize) && ib_summary_on())
        .then(|| b.bounds.lock().ok())
        .flatten();
    match summary {
        Some(mut s) => s.bounds(
            b.version(),
            bytes,
            off / size as usize,
            size,
            strip,
            scanned,
        ),
        None => {
            *scanned += count as u64;
            with_cut(scan_indices(bytes, size), size, strip)
        }
    }
}

/// `VMMATE_IB_SUMMARY` (default on, `0` off): [`index_bounds`] keeps per-block bounds of each
/// index buffer's contents version; off, every indexed draw scans all its indices.
fn ib_summary_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        crate::allon::on_value(vmmate_brand::var("VMMATE_IB_SUMMARY").ok().as_deref())
    })
}

/// The cut (primitive-restart) value of `size`-byte indices.
fn cut_value(size: u32) -> u32 {
    if size == 2 { 0xffff } else { u32::MAX }
}

/// The lowest and highest of the `size`-byte indices in `bytes` other than the cut value,
/// and whether the cut value occurs.
fn scan_indices(bytes: &[u8], size: u32) -> (IndexRange, bool) {
    let cut = cut_value(size);
    let (mut lo, mut hi, mut any, mut cuts) = (u32::MAX, 0u32, false, false);
    let mut see = |i: u32| {
        if i == cut {
            cuts = true;
        } else {
            any = true;
            lo = lo.min(i);
            hi = hi.max(i);
        }
    };
    if size == 2 {
        for c in bytes.as_chunks::<2>().0 {
            see(u32::from(u16::from_le_bytes(*c)));
        }
    } else {
        for c in bytes.as_chunks::<4>().0 {
            see(u32::from_le_bytes(*c));
        }
    }
    (any.then_some((lo, hi)), cuts)
}

/// The indices a draw reads from [`scan_indices`]' result: a strip skips the cut value (Metal
/// restarts there), any other topology reads it as an index.
fn with_cut((range, cuts): (IndexRange, bool), size: u32, strip: bool) -> IndexRange {
    if strip || !cuts {
        return range;
    }
    let c = cut_value(size);
    union(range, Some((c, c)))
}

fn union(a: IndexRange, b: IndexRange) -> IndexRange {
    match (a, b) {
        (Some((l0, h0)), Some((l1, h1))) => Some((l0.min(l1), h0.max(h1))),
        (a, None) => a,
        (None, b) => b,
    }
}

impl IndexSummary {
    /// [`index_bounds`] of `bytes`, the indices from index `first` of the buffer, at contents
    /// `version`: a range drawn before in this version is one lookup, a new one is read through
    /// the block summary ([`Self::blocks_bounds`]); fewer than [`SUMMARY_MIN`] indices are
    /// scanned directly. `scanned` counts the indices read.
    fn bounds(
        &mut self,
        version: u64,
        bytes: &[u8],
        first: usize,
        size: u32,
        strip: bool,
        scanned: &mut u64,
    ) -> IndexRange {
        let n = size as usize;
        let count = bytes.len() / n;
        let stamp = version.wrapping_add(1);
        if count < SUMMARY_MIN || stamp == 0 {
            *scanned += count as u64;
            return with_cut(scan_indices(bytes, size), size, strip);
        }
        if self.size != size {
            *self = IndexSummary {
                size,
                ..IndexSummary::default()
            };
        }
        if self.ranges_stamp != stamp {
            self.ranges.clear();
            self.ranges_stamp = stamp;
        }
        let key = (first as u64) << 32 | count as u64;
        if let Some(&hit) = self.ranges.get(&key) {
            return with_cut(hit, size, strip);
        }
        let raw = self.blocks_bounds(stamp, bytes, first, size, scanned);
        if self.ranges.len() >= SUMMARY_RANGES {
            self.ranges.clear();
        }
        self.ranges.insert(key, raw);
        with_cut(raw, size, strip)
    }

    /// The indices `bytes` from index `first` (as [`scan_indices`]): partial blocks at either
    /// end scanned, whole blocks from `blocks` (scanned now if not of version `stamp - 1`), or
    /// scanned directly when no whole block fits or `hi_block > SUMMARY_MAX_BLOCKS`.
    fn blocks_bounds(
        &mut self,
        stamp: u64,
        bytes: &[u8],
        first: usize,
        size: u32,
        scanned: &mut u64,
    ) -> (IndexRange, bool) {
        let n = size as usize;
        let count = bytes.len() / n;
        let (lo_block, hi_block) = (
            first.div_ceil(SUMMARY_BLOCK),
            first.saturating_add(count) / SUMMARY_BLOCK,
        );
        if lo_block >= hi_block || hi_block > SUMMARY_MAX_BLOCKS {
            *scanned += count as u64;
            return scan_indices(bytes, size);
        }
        if self.blocks.len() < hi_block {
            self.blocks.resize(hi_block, SummaryBlock::default());
        }
        let at = |i: usize| (i - first) * n;
        let (head, tail) = (
            scan_indices(&bytes[..at(lo_block * SUMMARY_BLOCK)], size),
            scan_indices(&bytes[at(hi_block * SUMMARY_BLOCK)..], size),
        );
        *scanned += (count - (hi_block - lo_block) * SUMMARY_BLOCK) as u64;
        let (mut range, mut cuts) = (union(head.0, tail.0), head.1 || tail.1);
        for (k, blk) in self.blocks[lo_block..hi_block].iter_mut().enumerate() {
            if blk.stamp != stamp {
                let start = at((lo_block + k) * SUMMARY_BLOCK);
                let (r, c) = scan_indices(&bytes[start..start + SUMMARY_BLOCK * n], size);
                *scanned += SUMMARY_BLOCK as u64;
                *blk = SummaryBlock {
                    stamp,
                    range: r,
                    cut: c,
                };
            }
            range = union(range, blk.range);
            cuts |= blk.cut;
        }
        (range, cuts)
    }
}

/// The places (0-based, ascending) of the strip cut value (all ones) among `count`
/// indices of `size` bytes at `off` in `b`. Same contract as [`index_bounds`].
fn strip_cuts(b: &Buf, off: usize, count: usize, size: u32) -> Vec<u32> {
    // SAFETY: as in index_bounds: a live shared-storage MTLBuffer, the caller checked
    // off + count * size <= len, GPU writes to it completed.
    let bytes =
        unsafe { std::slice::from_raw_parts(b.buffer.contents().add(off), count * size as usize) };
    let at = |i: usize| i as u32;
    if size == 2 {
        let c = bytes.as_chunks::<2>().0;
        c.iter()
            .enumerate()
            .filter(|(_, c)| **c == [0xff; 2])
            .map(|(i, _)| at(i))
            .collect()
    } else {
        let c = bytes.as_chunks::<4>().0;
        c.iter()
            .enumerate()
            .filter(|(_, c)| **c == [0xff; 4])
            .map(|(i, _)| at(i))
            .collect()
    }
}

/// D3D11_RECT clamped to the render target (Metal requires the scissor inside it).
pub(crate) fn clamp_rect(r: &Rect, w: u32, h: u32) -> (u32, u32, u32, u32) {
    let cx = |v: i32, max: u32| (v.max(0) as u32).min(max);
    let (l, t) = (cx(r.left, w), cx(r.top, h));
    let (rt, b) = (cx(r.right, w), cx(r.bottom, h));
    (l, t, rt.saturating_sub(l), b.saturating_sub(t))
}

/// Binds constant data: inline up to setBytes' 4 KiB limit, else from transient memory
/// (`ring`: reused once the GPU is done with the serial being encoded).
fn bind_bytes(
    e: &mut dyn Enc,
    dev: &Device,
    (ring, (encoding, completed)): (&mut crate::ring::Transient, (u64, u64)),
    vertex: bool,
    slot: u32,
    data: &[u8],
    op: u16,
) -> Result<(), ExecError> {
    if data.len() <= 4096 {
        e.set_bytes(vertex, slot, data);
        return Ok(());
    }
    let (b, off) = ring
        .upload(dev, data, encoding, completed)
        .map_err(|msg| ExecError::Metal { op, msg })?;
    if vertex {
        e.set_vertex_buffer(slot, &b, off, None);
    } else {
        e.set_fragment_buffer(slot, &b, off);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_comparison_names_slot_and_format() {
        let ty = TextureType::D2;
        assert_eq!(
            non_depth_line(
                "Pixel",
                (0xab, 12),
                7,
                Some(ty),
                Some((ty, PixelFormat::R8Unorm, 4, 2)),
            ),
            "comparison sampling of a non-depth texture: \"Pixel\" shader 00000000000000ab/12 t7 declares D2, bound D2 R8Unorm 4x2"
        );
        assert!(non_depth_line("Pixel", (1, 2), 3, None, None).ends_with("bound nothing"));
    }

    /// A buffer in the native registry counts as GPU-written up to the last MTL4
    /// group, so the classic CPU paths (`last_gpu_write() > completed`) wait for or order after a
    /// group that may still use it; one outside the registry keeps its own writes only.
    #[test]
    fn a_native_buffer_is_written_up_to_the_last_group() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = vmmate_metal::Device::system_default().expect("Metal device");
        let buf = |dev: &vmmate_metal::Device| Buf::new(dev.new_buffer(64).expect("buffer"), 64, 0);
        let b = buf(&dev);
        let horizon = Arc::new(AtomicU64::new(0));
        b.gpu_writes(3);
        b.follow_native(&horizon);
        assert_eq!(b.last_gpu_write(), 3, "no group yet");
        horizon.fetch_max(7, Ordering::Relaxed);
        assert_eq!(b.last_gpu_write(), 7, "a group that may write it");
        b.gpu_writes(9);
        assert_eq!(b.last_gpu_write(), 9, "a later classic write");
        b.follow_native(&Arc::new(AtomicU64::new(100)));
        assert_eq!(b.last_gpu_write(), 9, "the first horizon stays");
        assert_eq!(buf(&dev).last_gpu_write(), 0, "outside the registry");
        assert_eq!(
            b.last_gpu_write_for_read(),
            9,
            "a GPU-writable buffer: reads wait too"
        );
    }

    /// An upload-heap buffer (`va12_flags::GPU_READ_ONLY`) is read on the CPU without waiting for
    /// a native group still pending; a CPU write to it, and its own recorded GPU writes, still
    /// wait; the blit statistic compares the recorded writes only.
    #[test]
    fn an_upload_buffer_is_read_without_waiting_for_a_pending_group() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = vmmate_metal::Device::system_default().expect("Metal device");
        let b = Buf::new(dev.new_buffer(64).expect("buffer"), 64, 0);
        let horizon = Arc::new(AtomicU64::new(0));
        b.follow_native(&horizon);
        b.set_gpu_read_only();
        b.blit_writes(4);
        horizon.fetch_max(12, Ordering::Relaxed);
        let completed = 5;
        assert!(
            b.last_gpu_write_for_read() <= completed,
            "the read: no wait for group 12"
        );
        assert!(
            b.last_gpu_write() > completed,
            "a write or move: still after the group"
        );
        assert!(
            b.last_write_was_blit(),
            "the blit is its last recorded write"
        );
        b.gpu_writes(7);
        assert_eq!(
            b.last_gpu_write_for_read(),
            7,
            "its own GPU writes still count"
        );
        assert!(!b.last_write_was_blit());
    }

    /// CB-PAD: a grow covers the bytes the shader reads past the end, rounded up to 256,
    /// and adds at most 64 KiB of zeros.
    #[test]
    fn cb_grow_cap_covers_the_read_and_caps_the_tail() {
        // FFXIV: 4,560 bytes bound, 12,288 read
        assert_eq!(cb_grow_cap(4560, 0, 12288), Some(12288));
        assert_eq!(cb_grow_cap(32, 0, 4800), Some(4864));
        assert_eq!(cb_grow_cap(4096, 256, 4000), Some(4352));
        assert_eq!(cb_grow_cap(32, 16, 16), None, "nothing read past the end");
        assert_eq!(cb_grow_cap(32, 0, 32), None);
        assert_eq!(cb_grow_cap(16, 0, 65536), Some(65536));
        assert_eq!(
            cb_grow_cap(16, 0, 65536 + 32),
            None,
            "more than 64 KiB of zeros"
        );
        assert_eq!(
            cb_grow_cap(1 << 20, (1 << 20) - 16, 65536),
            Some((1 << 20) + 65536)
        );
        assert_eq!(
            cb_grow_cap(u64::MAX - 8, u64::MAX - 16, 64),
            None,
            "overflow"
        );
        assert!(cb_growable_len(4560));
        assert!(cb_growable_len(64 << 10));
        assert!(
            !cb_growable_len((64 << 10) + 1),
            "a constant ring never grows"
        );
        assert!(!cb_growable_len(4 << 20));
    }

    /// An arena whose source buffer is gone is dropped at the next miss, never at a hit
    /// (deterministic: no GPU work, and the test holds the only strong references).
    #[test]
    fn arenas_of_dead_buffers_go_at_the_next_miss() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = Device::system_default().expect("Metal device");
        let vb = || VertexBinding {
            buffer: Arc::new(Buf::new(dev.new_buffer(60).unwrap(), 60, 0)),
            stride: 6,
            offset: 0,
            size: u32::MAX,
        };
        let (mut arenas, mut counts) = (Vec::new(), RestrideCounts::default());
        let draw = |arenas: &mut Vec<Arena>, counts: &mut RestrideCounts, v: &VertexBinding| {
            arena_restride(arenas, counts, &dev, v, (0, 3), (1, 0))
                .unwrap()
                .is_some()
        };
        let (a, b) = (vb(), vb());
        assert!(draw(&mut arenas, &mut counts, &a) && draw(&mut arenas, &mut counts, &b));
        assert_eq!((counts.arenas, counts.dropped, arenas.len()), (2, 0, 2));
        drop(a);
        let c = vb();
        assert!(draw(&mut arenas, &mut counts, &c));
        assert_eq!((counts.arenas, counts.dropped, arenas.len()), (3, 1, 2));
        drop(b);
        assert!(draw(&mut arenas, &mut counts, &c));
        assert_eq!((counts.hits, counts.dropped, arenas.len()), (1, 1, 2));
    }

    /// A producer-memory conflict makes a fresh arena of the draw's own window, bound at its
    /// start, whatever the old arena's capacity.
    #[test]
    fn a_conflict_arena_is_sized_to_the_draw() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = Device::system_default().expect("Metal device");
        let buf = Arc::new(Buf::new_external(dev.new_buffer(600).unwrap(), 600, 0));
        let at = |offset| VertexBinding {
            buffer: buf.clone(),
            stride: 6,
            offset,
            size: u32::MAX,
        };
        let (mut arenas, mut counts) = (Vec::new(), RestrideCounts::default());
        // vertices 0..=63 from a binding at vertex 0, encoded at serial 5
        let r = arena_restride(&mut arenas, &mut counts, &dev, &at(0), (0, 63), (5, 0)).unwrap();
        assert_eq!(r.map(|(_, off, s)| (off, s)), Some((0, 8)));
        assert_eq!((arenas[0].meta.from, arenas[0].meta.cap), (0, 64));
        // the app rewrites vertex 10, which that draw (in flight) reads, then draws 10..=11
        // from a binding at vertex 5
        buf.buffer.write(60, &[9; 6]).unwrap();
        let r = arena_restride(&mut arenas, &mut counts, &dev, &at(30), (5, 6), (6, 0)).unwrap();
        assert_eq!(r.map(|(_, off, _)| off), Some(0));
        assert_eq!((arenas[0].meta.from, arenas[0].meta.cap), (5, 7));
        assert_eq!((counts.conflicts, counts.arenas, arenas.len()), (1, 2, 1));
    }

    /// Stride-0 copies are keyed on the element, not the count, and grow by powers of two up
    /// to the cap; other strides keep the count in the key and copy exactly it (no cap: the
    /// buffer bounds them).
    #[test]
    fn stride0_restride_copies_are_reused_across_counts() {
        let (k, n) = restride_plan(7, 0, 16, 3, 12, 0).unwrap();
        assert_eq!((k, n), ((7, 0, 16, 0, 12), 4));
        let (k2, _) = restride_plan(7, 0, 16, 1000, 12, 4).unwrap();
        assert_eq!(k, k2, "same key whatever the count");
        assert_eq!(restride_plan(7, 0, 16, 1000, 12, 4).unwrap().1, 1024);
        assert_eq!(
            restride_plan(7, 0, 16, 5, 12, 1024).unwrap().1,
            1024,
            "never shrinks"
        );
        // capacity carries over only for the same element (offset, width; stride 0 both)
        assert!(same_stride0_element(k, 0, 16, 12));
        assert!(!same_stride0_element(k, 0, 32, 12), "another offset");
        assert!(!same_stride0_element(k, 0, 16, 8), "another width");
        assert!(!same_stride0_element(k, 12, 16, 12), "a strided draw");
        // the cap: 64 MiB of 12-byte elements
        let max = MAX_RESTRIDE_BYTES / 12;
        assert!(restride_plan(7, 0, 0, max + 1, 12, 0).is_none());
        assert_eq!(restride_plan(7, 0, 0, max, 12, 0).unwrap().1, max);
        // other strides: no cap (the buffer bounds the copy), count in the key
        let big = MAX_RESTRIDE_BYTES;
        assert_eq!(
            restride_plan(7, 6, 0, big, 6, 0),
            Some(((7, 6, 0, big, 6), big))
        );
    }

    /// A UAV counter's buffer is pinned while a view or a binding holds its `CounterPin`,
    /// and no longer once all are gone (review of the perf9 block: re-attaching or
    /// destroying the view used to leave it pinned forever).
    #[test]
    fn counter_pins_are_counted() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = Device::system_default().expect("Metal device");
        let b = Arc::new(Buf::new(dev.new_buffer(64).unwrap(), 64, 0));
        assert!(!b.is_pinned());
        let view = CounterPin::new(b.clone(), 16);
        let binding = view.clone();
        let other = CounterPin::new(b.clone(), 32);
        assert!(b.is_pinned());
        drop(view);
        drop(other);
        assert!(b.is_pinned(), "a binding still holds it");
        drop(binding);
        assert!(!b.is_pinned(), "unpinned with the last reference");
        b.pin();
        assert!(b.is_pinned(), "a view's permanent pin is separate");
        assert_eq!(counter_scratch(0), COUNTER_SCRATCH);
        assert_eq!(counter_scratch(7) + 4, SO_COUNTER_SCRATCH);
    }

    /// The index summary answers exactly what a plain pass over the same indices answers:
    /// 16- and 32-bit contents with cut values, ranges on and off the block grid (empty, inside
    /// one block, spanning many), strips and lists, rewrites under new versions, and one
    /// summary used with both index sizes.
    #[test]
    fn index_summary_matches_a_plain_pass() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let plain = |bytes: &[u8], size: u32, strip: bool| -> IndexRange {
            let cut = if size == 2 { 0xffff } else { u32::MAX };
            let vals: Vec<u32> = if size == 2 {
                bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u32::from(u16::from_le_bytes(*c)))
                    .collect()
            } else {
                bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| u32::from_le_bytes(*c))
                    .collect()
            };
            let read: Vec<u32> = vals.into_iter().filter(|&v| !(strip && v == cut)).collect();
            Some((*read.iter().min()?, *read.iter().max()?))
        };
        let mut s = IndexSummary::default();
        let mut version = 0u64;
        for size in [2u32, 4, 2] {
            let n = size as usize;
            let count = 3000;
            let mut bytes = vec![0u8; count * n];
            for round in 0..30 {
                version += 1;
                for _ in 0..(if round == 0 { count } else { 40 }) {
                    let i = (next() as usize) % count;
                    let v = match next() % 8 {
                        0 => u32::MAX,
                        1 => 0,
                        _ => (next() % 70_000) as u32,
                    };
                    if size == 2 {
                        bytes[i * 2..i * 2 + 2].copy_from_slice(&(v as u16).to_le_bytes());
                    } else {
                        bytes[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
                    }
                }
                for _ in 0..200 {
                    let first = (next() as usize) % count;
                    let len = (next() as usize) % (count - first + 1);
                    let strip = next() & 1 == 0;
                    let r = &bytes[first * n..(first + len) * n];
                    assert_eq!(
                        s.bounds(version, r, first, size, strip, &mut 0),
                        plain(r, size, strip),
                        "size {size} version {version}: {first}+{len} strip {strip}"
                    );
                }
            }
        }
    }

    /// Ranges and whole summary blocks are read once per buffer version; an in-place write
    /// (`touch`) rescans; short ranges and producer memory are always read.
    #[test]
    fn index_bounds_are_cached_per_version() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = Device::system_default().expect("Metal device");
        // two summary blocks of 256 indices; block 1 starts 3, 9, 4, cut, 1
        let mut v = vec![4u16; 2 * SUMMARY_BLOCK];
        v[256..261].copy_from_slice(&[3, 9, 4, 0xffff, 1]);
        let idx: Vec<u8> = v.iter().flat_map(|i| i.to_le_bytes()).collect();
        let len = idx.len() as u64;
        let b = Buf::new(dev.new_buffer_with_bytes(&idx).unwrap(), len, 0);
        let all = v.len();
        let mut n = 0u64;
        assert_eq!(index_bounds(&b, 512, 3, 2, false, &mut n), Some((3, 9)));
        assert_eq!(n, 3, "inside one block: read directly");
        assert_eq!(
            index_bounds(&b, 0, all, 2, true, &mut n),
            Some((1, 9)),
            "restart skipped"
        );
        assert_eq!(n, 3 + 512, "both blocks scanned");
        assert_eq!(
            index_bounds(&b, 0, all, 2, false, &mut n),
            Some((1, 0xffff))
        );
        assert_eq!(n, 3 + 512, "same version: nothing read");
        // Changed behind the summary's back: whole blocks keep the answer of their version...
        b.buffer.write(600, &20u16.to_le_bytes()).unwrap();
        assert_eq!(index_bounds(&b, 0, all, 2, true, &mut n), Some((1, 9)));
        // (fewer than SUMMARY_MIN indices are not kept: always read)
        assert_eq!(index_bounds(&b, 600, 1, 2, false, &mut n), Some((20, 20)));
        assert_eq!(n, 3 + 512 + 1);
        // a range inside one block is kept as a range: read once per version
        assert_eq!(index_bounds(&b, 560, 40, 2, true, &mut n), Some((4, 20)));
        assert_eq!(index_bounds(&b, 560, 40, 2, true, &mut n), Some((4, 20)));
        assert_eq!(n, 3 + 512 + 1 + 40);
        // ...until the write is recorded, as every executor write does.
        b.touch();
        assert_eq!(index_bounds(&b, 0, all, 2, true, &mut n), Some((1, 20)));
        assert_eq!(n, 3 + 512 + 1 + 40 + 512, "new version: rescanned");
        let x = Buf::new_external(dev.new_buffer_with_bytes(&idx).unwrap(), len, 0);
        assert_eq!(index_bounds(&x, 0, all, 2, true, &mut n), Some((1, 9)));
        x.buffer.write(600, &7u16.to_le_bytes()).unwrap();
        x.buffer.write(0, &0u16.to_le_bytes()).unwrap();
        assert_eq!(
            index_bounds(&x, 0, all, 2, true, &mut n),
            Some((0, 9)),
            "external: rescanned"
        );
        assert_eq!(n, 3 + 512 + 1 + 40 + 512 + 2 * 512);
    }

    /// Out-of-range, overflowing, or empty index slices return None before touching the
    /// buffer pointer (including `off > b.len` with `count == 0`, as reached by indirect draws
    /// whose index buffer offset lies past the end).
    #[test]
    fn index_bounds_rejects_out_of_range_and_empty() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = Device::system_default().expect("Metal device");
        let idx: Vec<u8> = [1u16, 2, 3, 4, 5, 6, 7, 8]
            .iter()
            .flat_map(|i| i.to_le_bytes())
            .collect();
        let len = idx.len() as u64;
        let b = Buf::new(dev.new_buffer_with_bytes(&idx).unwrap(), len, 0);
        let mut n = 0u64;
        for (off, count, size) in [
            (len as usize + 4, 0, 2),
            (0xffff_fffc, 0, 2),
            (len as usize, 0, 2),
            (0, 0, 2),
            (len as usize + 4, 2, 2),
            (12, 3, 2),
            (usize::MAX - 2, 2, 2),
            (0, usize::MAX, 2),
            (0, 4, 0),
        ] {
            assert_eq!(
                index_bounds(&b, off, count, size, false, &mut n),
                None,
                "off={off} count={count} size={size}"
            );
            assert_eq!(n, 0, "nothing scanned for off={off} count={count}");
        }
        assert_eq!(index_bounds(&b, 4, 3, 2, false, &mut n), Some((3, 5)));
        assert_eq!(n, 3);
    }

    /// A draw ending past `SUMMARY_MAX_BLOCKS` scans directly (matching `scan_indices`) and
    /// leaves `blocks` empty.
    #[test]
    fn index_summary_caps_blocks_and_scans_past_limit() {
        let mut v = vec![7u16; 2 * SUMMARY_BLOCK];
        v[10] = 2;
        v[300] = 19;
        v[400] = 0xffff;
        let bytes: Vec<u8> = v.iter().flat_map(|i| i.to_le_bytes()).collect();
        let want_strip = with_cut(scan_indices(&bytes, 2), 2, true);
        let want_list = with_cut(scan_indices(&bytes, 2), 2, false);
        assert_eq!(want_strip, Some((2, 19)));
        assert_eq!(want_list, Some((2, 0xffff)));

        let mut s = IndexSummary::default();
        let mut scanned = 0u64;
        assert_eq!(
            s.bounds(
                1,
                &bytes,
                SUMMARY_MAX_BLOCKS * SUMMARY_BLOCK,
                2,
                true,
                &mut scanned
            ),
            want_strip
        );
        assert_eq!(scanned, (2 * SUMMARY_BLOCK) as u64);
        assert!(s.blocks.is_empty(), "blocks untouched past cap");

        let mut s = IndexSummary::default();
        let mut scanned = 0u64;
        assert_eq!(
            s.bounds(
                1,
                &bytes,
                (SUMMARY_MAX_BLOCKS - 1) * SUMMARY_BLOCK,
                2,
                false,
                &mut scanned
            ),
            want_list
        );
        assert_eq!(scanned, (2 * SUMMARY_BLOCK) as u64);
        assert!(s.blocks.is_empty(), "blocks untouched when straddling cap");
    }

    /// A working set of exactly `SUMMARY_RANGES` distinct ranges hits on reuse instead of
    /// clearing the range cache before lookup.
    #[test]
    fn index_summary_hits_full_range_working_set() {
        let mut v = [5u16; SUMMARY_MIN];
        v[0] = 2;
        v[SUMMARY_MIN - 1] = 11;
        let bytes: Vec<u8> = v.iter().flat_map(|i| i.to_le_bytes()).collect();
        let mut s = IndexSummary::default();
        let mut scanned = 0u64;
        for first in 0..SUMMARY_RANGES {
            assert_eq!(
                s.bounds(1, &bytes, first, 2, false, &mut scanned),
                Some((2, 11))
            );
        }
        assert_eq!(s.ranges.len(), SUMMARY_RANGES);
        let before = scanned;
        assert_eq!(
            s.bounds(1, &bytes, 0, 2, false, &mut scanned),
            Some((2, 11))
        );
        assert_eq!(scanned, before, "first range of 4096 hits");
        assert_eq!(
            s.bounds(1, &bytes, SUMMARY_RANGES - 1, 2, false, &mut scanned),
            Some((2, 11))
        );
        assert_eq!(scanned, before, "last range of 4096 hits");
        assert_eq!(
            s.bounds(1, &bytes, SUMMARY_RANGES, 2, false, &mut scanned),
            Some((2, 11))
        );
        assert_eq!(scanned, before + SUMMARY_MIN as u64, "4097th range misses");
        assert_eq!(s.ranges.len(), 1);
    }
}

#[cfg(test)]
mod restride_tests {
    use super::{
        ARENA_MAX_BYTES, ARENA_TOTAL_BYTES, ARENAS, ArenaKey, ArenaMeta, ArenaPlan, BUSY_SPANS,
        arena_fill, arena_plan, busy_add, busy_overlaps, instance_first, needs_restride, restride,
        restride_arena_switch, restride_range, restride_unless_busy, robust_cut,
        robust_vertex_switch,
    };

    /// Default on: only `0` refuses draws past a vertex buffer's end.
    #[test]
    fn robust_vertex_is_on_unless_zero() {
        assert!(robust_vertex_switch(None));
        for v in ["1", "", "on", "00", " 0"] {
            assert!(robust_vertex_switch(Some(v)), "{v:?}");
        }
        assert!(!robust_vertex_switch(Some("0")));
    }

    /// The zero-padded copy of a draw reading vertices 0..=4 of a 12-byte stride whose buffer
    /// (from offset 4) ends 6 bytes into vertex 2: elements (0, 8) and (8, 4) per vertex. Vertex
    /// 2's first element (bytes 28..36) is cut by the end at 34 and reads 0 whole; vertices 3
    /// and 4 lie past the end and read 0 (D3D11.3 functional spec 8.19.2).
    #[test]
    fn robust_cut_zeroes_elements_the_end_cuts() {
        let src: Vec<u8> = (1..=34).collect();
        let (offset, stride) = (4, 12);
        let mut out = restride(&src, offset, stride, 5, stride);
        assert_eq!(out.len(), 60);
        robust_cut(&mut out, src.len(), (offset, stride, 12), &[(0, 8), (8, 4)]);
        assert_eq!(&out[..24], &src[4..28], "vertices 0 and 1 whole");
        assert_eq!(out[24..], [0u8; 36], "vertex 2 cut, 3 and 4 past the end");
        // the same end, elements (0, 4) and (4, 4): vertex 2's first one is whole (28..32)
        let mut out = restride(&src, offset, stride, 5, stride);
        robust_cut(&mut out, src.len(), (offset, stride, 12), &[(0, 4), (4, 4)]);
        assert_eq!(
            &out[..28],
            &src[4..32],
            "vertex 2's first element is inside"
        );
        assert_eq!(out[28..], [0u8; 32]);
    }

    /// A stride the copy rounds up (6 -> 8) and stride 0 (one element read by every vertex).
    #[test]
    fn robust_cut_rounded_and_zero_strides() {
        let src: Vec<u8> = (1..=16).collect();
        let mut out = restride(&src, 0, 6, 4, 6);
        robust_cut(&mut out, src.len(), (0, 6, 8), &[(0, 4), (4, 2)]);
        assert_eq!(out[..8], [1, 2, 3, 4, 5, 6, 0, 0]);
        assert_eq!(out[8..16], [7, 8, 9, 10, 11, 12, 0, 0]);
        // vertex 2 (bytes 12..18): (12..16) inside, (16..18) past the end
        assert_eq!(out[16..24], [13, 14, 15, 16, 0, 0, 0, 0]);
        assert_eq!(out[24..], [0u8; 8]);
        // stride 0 at offset 12: an 8-byte element cut by the end reads 0 at every vertex; a
        // 4-byte one is whole and left alone
        let mut out = restride(&src, 12, 0, 3, 8);
        robust_cut(&mut out, src.len(), (12, 0, 8), &[(0, 8)]);
        assert_eq!(out, vec![0u8; 24]);
        let mut out = restride(&src, 12, 0, 3, 4);
        robust_cut(&mut out, src.len(), (12, 0, 4), &[(0, 4)]);
        assert_eq!(out, [13, 14, 15, 16].repeat(3));
    }

    /// A binding offset past the buffer's end: every vertex reads 0.
    #[test]
    fn robust_cut_offset_past_the_end() {
        let src = [7u8; 8];
        let mut out = restride(&src, 12, 4, 3, 4);
        robust_cut(&mut out, src.len(), (12, 4, 4), &[(0, 4)]);
        assert_eq!(out, vec![0u8; 12]);
    }

    /// Default on since the FC1 flip: only `0` turns arenas off.
    #[test]
    fn restride_arena_is_on_unless_zero() {
        assert!(restride_arena_switch(None));
        for v in ["1", "", "on", "00", " 0"] {
            assert!(restride_arena_switch(Some(v)), "{v:?}");
        }
        assert!(!restride_arena_switch(Some("0")));
    }

    #[test]
    fn odd_strides_are_repacked_four_byte_aligned() {
        assert!(
            needs_restride(0) && !needs_restride(12) && needs_restride(6) && needs_restride(13)
        );
        // 3 vertices of stride 6 after a 2-byte offset
        let src: Vec<u8> = (0..20).collect();
        let out = restride(&src, 2, 6, 3, 6);
        assert_eq!(out.len(), 24);
        assert_eq!(&out[0..6], &[2, 3, 4, 5, 6, 7]);
        assert_eq!(&out[8..14], &[8, 9, 10, 11, 12, 13]);
        assert_eq!(&out[16..22], &[14, 15, 16, 17, 18, 19]);
        assert_eq!(&out[6..8], &[0, 0]);
        // a short last vertex (only its fetched elements are inside the buffer)
        let out = restride(&src[..17], 2, 6, 3, 6);
        assert_eq!(&out[16..19], &[14, 15, 16]);
        assert_eq!(&out[19..22], &[0, 0, 0]);
        // nothing drawn
        assert_eq!(restride(&src, 0, 6, 0, 6).len(), 4);
    }

    /// Stride 0: every vertex gets the same `width` bytes (the element the draw fetches).
    #[test]
    fn stride_zero_repeats_one_element() {
        let src: Vec<u8> = (0..16).collect();
        let out = restride(&src, 4, 0, 3, 6);
        assert_eq!(out.len(), 24);
        for v in 0..3 {
            assert_eq!(&out[v * 8..v * 8 + 6], &[4, 5, 6, 7, 8, 9], "vertex {v}");
            assert_eq!(&out[v * 8 + 6..v * 8 + 8], &[0, 0]);
        }
    }

    /// An arena copies what a draw reads and the arena lacks for the version, once.
    #[test]
    fn arena_fill_copies_each_vertex_once_per_version() {
        assert_eq!(
            arena_fill(None, 10, 20, false),
            ([Some((10, 20)), None], Some((10, 20)))
        );
        assert_eq!(
            arena_fill(Some((10, 20)), 12, 20, false),
            ([None, None], Some((10, 20)))
        );
        assert_eq!(
            arena_fill(Some((10, 20)), 5, 25, false),
            ([Some((5, 9)), Some((21, 25))], Some((5, 25)))
        );
        // a range past the end also copies the gap: the arena holds one interval
        assert_eq!(
            arena_fill(Some((10, 20)), 30, 31, false),
            ([None, Some((21, 31))], Some((10, 31)))
        );
        // producer memory: what the draw reads, every draw
        assert_eq!(
            arena_fill(Some((10, 20)), 12, 13, true),
            ([Some((12, 13)), None], None)
        );
    }

    /// A range lands where the whole-buffer layout puts it (vertex v at v * stride4).
    #[test]
    fn restride_range_matches_restride() {
        let src: Vec<u8> = (0..64).collect();
        let whole = restride(&src, 2, 6, 10, 6);
        let mut part = vec![0u8; 3 * 8];
        restride_range(&src, 2, 6, 8, 4, &mut part);
        assert_eq!(&part[..], &whole[4 * 8..7 * 8]);
        // a short last vertex, then vertices past the end left as they are
        let mut tail = vec![0xAAu8; 3 * 8];
        restride_range(&src[..17], 2, 6, 8, 2, &mut tail);
        assert_eq!(&tail[0..3], &[14, 15, 16]);
        assert_eq!(&tail[3..8], &[0xAA; 5]);
        assert_eq!(&tail[8..], &[0xAA; 16]);
    }

    /// A range wholly below the filled one copies up to it (the gap too: one interval); an
    /// adjacent one copies only itself.
    #[test]
    fn arena_fill_below_and_adjacent() {
        assert_eq!(
            arena_fill(Some((10, 20)), 2, 5, false),
            ([Some((2, 9)), None], Some((2, 20)))
        );
        assert_eq!(
            arena_fill(Some((10, 20)), 21, 25, false),
            ([None, Some((21, 25))], Some((10, 25)))
        );
        assert_eq!(
            arena_fill(Some((10, 20)), 4, 9, false),
            ([Some((4, 9)), None], Some((4, 20)))
        );
    }

    fn meta(key: ArenaKey, version: u64, from: u64, cap: u64) -> ArenaMeta {
        ArenaMeta {
            key,
            version,
            from,
            cap,
        }
    }

    #[test]
    fn arena_plan_reuses_finds_resizes_and_maps_the_binding() {
        let key = (0x1000, 6, 2);
        let s4 = 8;
        // nothing kept: a window from the binding's first vertex, power of two, clamped to the source
        assert_eq!(
            arena_plan::<ArenaMeta>(&[], key, 1, false, (100, 102), 1000, s4),
            ArenaPlan::New {
                from: 100,
                cap: 4,
                replace: None,
                evict: 0,
                over_bytes: 0,
                bind: 0
            }
        );
        assert_eq!(
            arena_plan::<ArenaMeta>(&[], key, 1, false, (100, 102), 102, s4),
            ArenaPlan::New {
                from: 100,
                cap: 3,
                replace: None,
                evict: 0,
                over_bytes: 0,
                bind: 0
            }
        );
        let other = meta((0x2000, 6, 2), 1, 0, 64);
        let kept = [other, meta(key, 1, 100, 8)];
        // inside the window, same version: bound at the binding's vertex within the arena
        assert_eq!(
            arena_plan(&kept, key, 1, false, (103, 107), 1000, s4),
            ArenaPlan::Hit { at: 1, bind: 3 * 8 }
        );
        // another version: replaced, from the binding (the old window no longer holds)
        assert_eq!(
            arena_plan(&kept, key, 2, false, (103, 107), 1000, s4),
            ArenaPlan::New {
                from: 103,
                cap: 8,
                replace: Some(1),
                evict: 0,
                over_bytes: 0,
                bind: 0
            }
        );
        // producer memory: any version is the same arena
        assert_eq!(
            arena_plan(&kept, key, 2, true, (103, 107), 1000, s4),
            ArenaPlan::Hit { at: 1, bind: 3 * 8 }
        );
        // past the window, same version: regrown from the old start (both bindings fit)
        assert_eq!(
            arena_plan(&kept, key, 1, false, (104, 120), 1000, s4),
            ArenaPlan::New {
                from: 100,
                cap: 32,
                replace: Some(1),
                evict: 0,
                over_bytes: 0,
                bind: 4 * 8
            }
        );
        // a binding below the window: a window from it
        assert_eq!(
            arena_plan(&kept, key, 1, false, (90, 95), 1000, s4),
            ArenaPlan::New {
                from: 90,
                cap: 8,
                replace: Some(1),
                evict: 0,
                over_bytes: 0,
                bind: 0
            }
        );
        // a new key with ARENAS kept evicts the least recently used
        let full: Vec<ArenaMeta> = (0..ARENAS).map(|i| meta((i, 6, 2), 1, 0, 8)).collect();
        assert!(matches!(
            arena_plan(&full, key, 1, false, (0, 3), 1000, s4),
            ArenaPlan::New {
                replace: None,
                evict: 1,
                over_bytes: 0,
                ..
            }
        ));
    }

    #[test]
    fn arena_plan_clamps_then_falls_back_at_the_limit() {
        let key = (0x1000, 6, 2);
        let s4 = 8;
        let max = ARENA_MAX_BYTES / s4;
        // a window that fits but whose power of two would not: clamped, not refused
        let need = max / 2 + 1;
        assert_eq!(
            arena_plan::<ArenaMeta>(&[], key, 1, false, (5, 5 + need - 1), u64::MAX, s4),
            ArenaPlan::New {
                from: 5,
                cap: max,
                replace: None,
                evict: 0,
                over_bytes: 0,
                bind: 0
            }
        );
        // a binding far into a large buffer: the window starts there, not at vertex 0
        assert_eq!(
            arena_plan::<ArenaMeta>(&[], key, 1, false, (10 * max, 10 * max + 9), u64::MAX, s4),
            ArenaPlan::New {
                from: 10 * max,
                cap: 16,
                replace: None,
                evict: 0,
                over_bytes: 0,
                bind: 0
            }
        );
        // regrowing the kept arena from its start would pass the limit: a window from the
        // binding instead (replacing it), not the per-draw path
        let kept = [meta(key, 1, 0, 64)];
        assert_eq!(
            arena_plan(&kept, key, 1, false, (10 * max, 10 * max + 9), u64::MAX, s4),
            ArenaPlan::New {
                from: 10 * max,
                cap: 16,
                replace: Some(0),
                evict: 0,
                over_bytes: 0,
                bind: 0
            }
        );
        // a window larger than the limit: the per-draw path
        assert_eq!(
            arena_plan::<ArenaMeta>(&[], key, 1, false, (0, max), u64::MAX, s4),
            ArenaPlan::Fallback
        );
    }

    /// Past ARENA_TOTAL_BYTES the least recently used arenas go, however few are kept; the
    /// arena a new one replaces leaves its bytes.
    #[test]
    fn arena_plan_evicts_by_total_bytes() {
        let s4 = 8;
        let quarter = ARENA_TOTAL_BYTES / 4 / s4;
        let q = |i: usize| meta((0x100 + i, 6, 2), 1, 0, quarter);
        let small = |i: usize| meta((0x200 + i, 6, 2), 1, 0, 8);
        let key = (0x1000, 6, 2);
        // four quarters kept: a small new arena pushes the least recently used one out
        let full = [q(0), q(1), q(2), q(3)];
        assert!(matches!(
            arena_plan(&full, key, 1, false, (0, 3), 1000, s4),
            ArenaPlan::New {
                replace: None,
                evict: 1,
                over_bytes: 1,
                ..
            }
        ));
        // a quarter-sized new arena: the two small least recently used ones go, then it fits
        let mixed = [q(0), q(1), q(2), small(0), small(1)];
        assert!(matches!(
            arena_plan(&mixed, key, 1, false, (0, quarter - 1), u64::MAX, s4),
            ArenaPlan::New {
                cap,
                evict: 2,
                over_bytes: 2,
                ..
            } if cap == quarter
        ));
        // another version of the most recent key: it replaces that arena, nothing else goes
        assert!(matches!(
            arena_plan(&full, full[0].key, 2, false, (0, quarter - 1), u64::MAX, s4),
            ArenaPlan::New {
                replace: Some(0),
                evict: 0,
                over_bytes: 0,
                ..
            }
        ));
    }

    /// Spans draws in flight read merge when they overlap or touch, keep the newest serial,
    /// and fold into their hull past BUSY_SPANS.
    #[test]
    fn busy_spans_merge_and_fold_into_their_hull() {
        let mut b = Vec::new();
        busy_add(&mut b, (10, 19), 5);
        busy_add(&mut b, (20, 29), 6);
        assert_eq!(b, vec![((10, 29), 6)]);
        busy_add(&mut b, (100, 109), 7);
        assert!(busy_overlaps(&b, (25, 40)) && busy_overlaps(&b, (109, 200)));
        assert!(!busy_overlaps(&b, (30, 99)) && !busy_overlaps(&b, (0, 9)));
        // a span bridging both merges all three
        busy_add(&mut b, (25, 105), 3);
        assert_eq!(b, vec![((10, 109), 7)]);
        let mut b = Vec::new();
        let n = BUSY_SPANS as u64;
        for i in 0..=n {
            busy_add(&mut b, (i * 10, i * 10 + 1), i);
        }
        assert_eq!(b, vec![((0, n * 10 + 1), n)]);
    }

    /// Copy on conflict: under busy spans a producer-memory rewrite writes only changed
    /// vertices, and a changed vertex a draw in flight reads stops it untouched.
    #[test]
    fn producer_rewrites_under_draws_in_flight_compare_first() {
        // 4 source vertices of stride 3 after a 1-byte offset; arena stride 4, from vertex 0
        let src: Vec<u8> = (0..13).collect();
        let layout = (1, 3, 4);
        let mut arena = vec![0u8; 16];
        restride_range(&src, 1, 3, 4, 0, &mut arena);
        let busy = [((1, 2), 9)];
        assert_eq!(
            restride_unless_busy(&src, layout, 0, &mut arena, &busy),
            Some(0)
        );
        let mut changed = src.clone();
        changed[1] = 99; // vertex 0, no draw in flight reads it
        assert_eq!(
            restride_unless_busy(&changed, layout, 0, &mut arena, &busy),
            Some(3)
        );
        assert_eq!(arena[0], 99);
        changed[4] = 77; // vertex 1, read by a draw in flight
        let before = arena.clone();
        assert_eq!(
            restride_unless_busy(&changed, layout, 0, &mut arena, &busy),
            None
        );
        assert_eq!(arena, before);
    }

    /// The per-instance copy starts low enough for either stage-in formula and ends at the
    /// last element both read.
    #[test]
    fn instance_first_covers_both_step_rate_formulas() {
        for start in 0..12u32 {
            for rate in 1..6u32 {
                for count in 1..12u32 {
                    let first = instance_first(start, rate);
                    let last = u64::from(start) + u64::from(count - 1) / u64::from(rate);
                    for i in 0..count {
                        for at in [
                            u64::from(start) + u64::from(i / rate),
                            u64::from((start + i) / rate),
                        ] {
                            assert!(first <= at && at <= last, "{start} {rate} {count} {i}");
                        }
                    }
                }
            }
        }
        assert_eq!(instance_first(5, 0), 5);
    }
}
