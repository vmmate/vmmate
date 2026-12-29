//! Compute shaders and unordered access views (protocol 1.3).
//!
//! - **State.** Compute bindings (shader, constant buffers, shader resources, samplers,
//!   UAVs of `ShaderStage::Compute`) live in [`ComputeState`], independent of passes: a
//!   `BeginPass` does not reset them (the producer sends compute changes only). Pixel
//!   shader UAVs are pass state in `bind::Bindings` like every other draw binding.
//! - **Dispatch.** A dispatch ends the open render encoder (the pass resumes with Load at
//!   its next draw, like a blit) and encodes into the command buffer's compute encoder
//!   (one per run of dispatches; bindings are re-sent only when dirty or after a new
//!   encoder). Indirect group counts come from the GPU: a one-thread kernel first copies
//!   them into a scratch slot, zeroed if any exceeds D3D's 65535 (D3D drops such
//!   dispatches; Metal would run 2^32 groups).
//! - **Hazards.** Every resource is hazard-tracked by Metal (the default tracking mode),
//!   so writes are ordered across encoders (compute -> render -> blit) and between the
//!   dispatches of one serial compute encoder. Within a render encoder Metal does not
//!   order pixel-shader UAV writes against later draws (D3D11 does), and a fragment ->
//!   fragment memory barrier did not either on Apple GPUs: the draw after a UAV-writing
//!   draw starts a new render encoder (the pass resumes with Load).
//! - **CPU readers.** Buffers the GPU writes stop having authoritative CPU contents
//!   until that work completes (`bind::Buf::gpu_write`); the few CPU readers (index
//!   range check, constant buffer padding, buffer copies, readback) wait for it first
//!   ([`Executor::cpu_current`]). Buffers with views are never renamed: updates with GPU
//!   work pending become ordered blits.
//! - **UAV kinds.** Raw and structured UAVs are `device uint *` + a byte size (the
//!   translator bounds-checks every access, so an unbound slot gets a zero-size dummy:
//!   loads read 0, stores are dropped, as D3D defines); typed UAVs are read-write
//!   textures: texture views of a mip level, or texture buffers over buffer views.
//! - **Clears.** Texture UAVs clear as a one-attachment render pass (every texture is a
//!   render target here) with a colour that stores exactly D3D's bits
//!   (`formats::clear_color`); buffer UAVs with a byte-pattern fill kernel.
//! - **Counters.** Append/consume counters translate only with `VMMATE_DXBC_NEXT` on (the
//!   default; `=0` off, `shader::dxbc_next`; the translator refuses them otherwise). Then a D3D11 buffer
//!   view created with the APPEND or COUNTER flag gets its own 4-byte GPU counter word
//!   (`Uav::own_counter`), bound at buffer(8 + n) like a D3D12 counter in app memory; an
//!   explicit initial count at bind is written into it through the ordered buffer update
//!   path, and `CopyStructureCount` copies the word on the GPU. With `=0` (or
//!   for a view with neither flag) the view's counter is the CPU value it was last bound
//!   with, which `CopyStructureCount` writes.

use crate::bind::{
    self, Buf, CB_SLOTS, Cb, SAMPLER_SLOTS, SRV_SLOTS, UAV_SLOTS, UavBind, UavSlotKind,
};
use crate::formats::{self, dxgi, pixel_format};
use crate::shader::Shader;
use crate::{ExecError, Executor, Object, View, ViewSpec};
use std::sync::Arc;
use vmmate_dxbc::msl::{CBUFFER_SLOT_BASE, UAV_BUFFER_SLOT_BASE, UAV_SIZES_SLOT};
use vmmate_dxil::msl::UAV_COUNTER_SLOT_BASE;
use vmmate_gpuclear::{BufferView, ClearError, ClearPlan, ClearValue, ViewFormat};
use vmmate_gpucmd::cmd::{ShaderStage, UavDesc, ViewKind};
use vmmate_gpucmd::{Ext, List};
use vmmate_metal::{
    Buffer, ColorTarget, ComputeEncoder, ComputePipeline, Device, Layers, Load, RenderPass,
    Sampler, Texture, TextureType, TextureUsage,
};

/// D3D11_BIND_UNORDERED_ACCESS.
pub const BIND_UNORDERED_ACCESS: u32 = 0x80;
/// D3D11_BUFFER_UAV_FLAG_RAW.
const UAV_FLAG_RAW: u32 = 1;
/// D3D11_BUFFER_UAV_FLAG_APPEND | D3D11_BUFFER_UAV_FLAG_COUNTER.
const UAV_FLAG_APPEND_COUNTER: u32 = 2 | 4;
/// D3D11_SRV_DIMENSION_BUFFER / BUFFEREX, D3D11_UAV_DIMENSION_BUFFER.
pub const DIM_BUFFER: u32 = 1;
pub const DIM_BUFFEREX: u32 = 11;

/// An unordered access view.
pub(crate) struct Uav {
    pub target: UavTarget,
    /// The viewed resource's id (the native-list side's backfill, `d12n::glue`).
    pub resource: u32,
    /// The hidden append/consume counter (see the module docs).
    pub counter: u32,
    /// Protocol 1.18 `Ext::UavCounter`: the counter lives in app memory (D3D12's counter
    /// resource), 4 bytes at this byte offset of the buffer; shaders update it on the GPU.
    pub ext_counter: Option<Arc<bind::CounterPin>>,
    /// D3D11 append / counter views with `VMMATE_DXBC_NEXT` on: the view's own GPU
    /// counter word (see the module docs).
    pub own_counter: Option<Arc<bind::CounterPin>>,
}

pub(crate) enum UavTarget {
    /// Bytes `offset..offset + size` of `buf`; `typed` is the texture buffer of a typed
    /// view (None for raw / structured views).
    Buffer {
        buf: Arc<Buf>,
        offset: u64,
        size: u64,
        typed: Option<Arc<Texture>>,
        /// A typed view on the address path (its DXGI format; 0: `typed` is the view).
        /// `typed` is then a zero texel: only heap records reach the data (dheap.rs).
        addr_fmt: u32,
    },
    /// One mip level of a texture (all of the view's slices / depth planes).
    Texture(View),
}

impl Uav {
    pub fn bind(&self) -> UavBind {
        match &self.target {
            UavTarget::Buffer {
                buf,
                offset,
                size,
                typed,
                ..
            } => UavBind {
                // A typed view of 1- or 2-byte texels may not be word-addressable.
                words: (offset.is_multiple_of(4) && size.is_multiple_of(4))
                    .then(|| (buf.clone(), *offset, *size)),
                texture: typed.clone(),
                parent: None,
                counter: self
                    .ext_counter
                    .clone()
                    .or_else(|| self.own_counter.clone()),
            },
            UavTarget::Texture(v) => UavBind {
                words: None,
                texture: Some(v.texture.clone()),
                parent: (!Arc::ptr_eq(&v.texture, &v.parent)).then(|| v.parent.clone()),
                counter: None,
            },
        }
    }
}

/// Where a dispatch's thread group counts come from.
pub(crate) enum Groups {
    Direct(u32, u32, u32),
    /// Three u32s at a byte offset of a buffer (D3D11 DispatchIndirect), and D3D12
    /// ExecuteIndirect's count gate when it has one (`Ext::IndirectCount`).
    Indirect(Arc<Buf>, u32, Option<crate::exec::indirect::Gate>),
}

/// Compute bindings (see the module docs) and what the open compute encoder has.
pub(crate) struct ComputeState {
    pub shader: Option<Arc<Shader>>,
    cbs: [Cb; CB_SLOTS],
    cb_bytes: [Vec<u8>; CB_SLOTS],
    srvs: [Option<Arc<Texture>>; SRV_SLOTS],
    srv_bound: u128,
    samplers: [Option<Arc<Sampler>>; SAMPLER_SLOTS],
    pub(crate) uavs: [Option<UavBind>; UAV_SLOTS],
    dirty_cbs: u16,
    /// Constant buffer slots last sent as a padded CPU copy (refreshed on every dispatch when
    /// backed by a producer-owned external buffer).
    cb_padded: u16,
    /// Constant buffer slots currently bound to a protocol 1.41 `Ext::CbSlab` buffer.
    cb_slab_bound: u16,
    /// Bytes readable at each constant buffer slot since its last send: a shader declaring
    /// more (a sized `constant` struct may be read whole) re-sends the slot, padded.
    cb_sent: [u32; CB_SLOTS],
    /// Bumped whenever the encoder may be a new one (`all_dirty`; `dheap`).
    pub encoders: u64,
    dirty_srvs: u128,
    /// SRV slots set since the last dispatch (the shader's SRV buffers are sent again when one
    /// of theirs changed; `dirty_srvs` stays for its texture slots).
    srv_changed: u128,
    dirty_samplers: u16,
    dirty_uavs: bool,
    /// The pipeline bound in the open compute encoder (its address; 0 = none).
    bound: usize,
    scratch: Vec<u8>,
    /// Padded constant buffer sends and their bytes (`Stats::cb_pad_binds`).
    pub(crate) cb_pad_binds: u64,
    pub(crate) cb_pad_bytes: u64,
    /// Buffers sent padded that may grow (`bind::want_grow`), with the size each needs.
    pub(crate) cb_grow: Vec<(Arc<Buf>, u64)>,
}

fn bits16(m: u16) -> impl Iterator<Item = usize> {
    (0..16).filter(move |i| m & (1 << i) != 0)
}

fn bits128(mut m: u128) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        if m == 0 {
            return None;
        }
        let i = m.trailing_zeros() as usize;
        m &= m - 1;
        Some(i)
    })
}

impl ComputeState {
    pub fn new() -> Self {
        ComputeState {
            shader: None,
            cbs: [const { Cb::None }; CB_SLOTS],
            cb_bytes: [const { Vec::new() }; CB_SLOTS],
            srvs: [const { None }; SRV_SLOTS],
            srv_bound: 0,
            samplers: [const { None }; SAMPLER_SLOTS],
            uavs: [const { None }; UAV_SLOTS],
            dirty_cbs: u16::MAX,
            cb_padded: 0,
            cb_slab_bound: 0,
            cb_sent: [0; CB_SLOTS],
            encoders: 0,
            dirty_srvs: u128::MAX,
            srv_changed: 0,
            dirty_samplers: u16::MAX,
            dirty_uavs: true,
            bound: 0,
            scratch: Vec::new(),
            cb_pad_binds: 0,
            cb_pad_bytes: 0,
            cb_grow: Vec::new(),
        }
    }

    /// The resources bound for the next dispatch, by identity (async compute hazards, `lanes`):
    /// UAVs as writes, SRVs as reads. Descriptor heap accesses are not seen.
    pub(crate) fn for_each_resource(&self, mut f: impl FnMut(u64, bool)) {
        for u in self.uavs.iter().flatten() {
            if let Some((b, _, _)) = &u.words {
                f(Arc::as_ptr(b) as u64, true);
            }
            if let Some(t) = u.parent.as_ref().or(u.texture.as_ref()) {
                f(Arc::as_ptr(t) as u64, true);
            }
        }
        for n in bits128(self.srv_bound) {
            if let Some(t) = &self.srvs[n] {
                f(Arc::as_ptr(t) as u64, false);
            }
        }
    }

    /// A new compute encoder: everything must be sent again.
    pub(crate) fn all_dirty(&mut self) {
        self.encoders = self.encoders.wrapping_add(1);
        self.dirty_cbs = u16::MAX;
        self.dirty_srvs = u128::MAX;
        self.dirty_samplers = u16::MAX;
        self.dirty_uavs = true;
        self.bound = 0;
    }

    pub fn set_shader(&mut self, s: Option<Arc<Shader>>) {
        self.shader = s;
        // other padding sizes, other UAV slot kinds
        self.dirty_cbs = u16::MAX;
        self.dirty_uavs = true;
        // texture(112-127) holds the previous shader's typed UAVs or SRVs t112-t127
        self.dirty_srvs |= crate::bind::UAV_TEXTURE_SLOTS;
    }

    pub fn set_cb(&mut self, slot: usize, cb: Cb) {
        let slab = matches!(&cb, Cb::Buffer(b, _, _) if b.is_cb_slab());
        self.cbs[slot] = cb;
        self.dirty_cbs |= 1 << slot;
        self.cb_padded &= !(1 << slot);
        if slab {
            self.cb_slab_bound |= 1 << slot;
        } else {
            self.cb_slab_bound &= !(1 << slot);
        }
    }

    /// [`Self::set_cb`], returning what the slot held.
    pub fn replace_cb(&mut self, slot: usize, cb: Cb) -> Cb {
        let slab = matches!(&cb, Cb::Buffer(b, _, _) if b.is_cb_slab());
        self.dirty_cbs |= 1 << slot;
        self.cb_padded &= !(1 << slot);
        if slab {
            self.cb_slab_bound |= 1 << slot;
        } else {
            self.cb_slab_bound &= !(1 << slot);
        }
        std::mem::replace(&mut self.cbs[slot], cb)
    }

    /// Whether any compute constant-buffer slot currently holds an `Ext::CbSlab` buffer.
    pub fn has_cb_slab(&self) -> bool {
        self.cb_slab_bound != 0
    }

    pub fn set_cb_bytes(&mut self, slot: usize, bytes: &[u8]) {
        if bytes.is_empty() {
            return self.set_cb(slot, Cb::None);
        }
        let v = &mut self.cb_bytes[slot];
        v.clear();
        v.extend_from_slice(bytes);
        self.set_cb(slot, Cb::Bytes);
    }

    pub fn set_srv(&mut self, slot: usize, t: Option<Arc<Texture>>) {
        let bit = 1u128 << slot;
        if t.is_some() {
            self.srv_bound |= bit;
        } else {
            self.srv_bound &= !bit;
        }
        self.srvs[slot] = t;
        self.dirty_srvs |= bit;
        self.srv_changed |= bit;
    }

    pub fn set_sampler(&mut self, slot: usize, s: Option<Arc<Sampler>>) {
        self.samplers[slot] = s;
        self.dirty_samplers |= 1 << slot;
    }

    pub fn set_uav(&mut self, slot: usize, u: Option<UavBind>) {
        self.uavs[slot] = u;
        self.dirty_uavs = true;
    }

    /// A buffer was renamed (copy-on-write update): constant buffer bindings follow it.
    pub fn replace_buffer(&mut self, old: &Arc<Buf>, new: &Arc<Buf>) {
        for (n, cb) in self.cbs.iter_mut().enumerate() {
            if let Cb::Buffer(b, _, _) = cb
                && Arc::ptr_eq(b, old)
            {
                *b = new.clone();
                self.dirty_cbs |= 1 << n;
            }
        }
    }

    /// A texture (or view) was recreated with pixel-format-view usage.
    pub fn replace_texture(&mut self, old: &Arc<Texture>, new: &Arc<Texture>) {
        for n in bits128(self.srv_bound) {
            if self.srvs[n].as_ref().is_some_and(|t| Arc::ptr_eq(t, old)) {
                self.srvs[n] = Some(new.clone());
                self.dirty_srvs |= 1 << n;
                self.srv_changed |= 1 << n;
            }
        }
        if bind::replace_uav_textures(&mut self.uavs, old, new) {
            self.dirty_uavs = true;
        }
    }

    /// Bound buffers a dispatch makes the CPU read (constant buffers padded from their
    /// contents) whose GPU writes may be pending.
    fn cpu_read_buffers(&self, sh: &Shader, completed: u64) -> Vec<Arc<Buf>> {
        bits16(sh.cbuffers)
            .filter_map(|n| match &self.cbs[n] {
                Cb::Buffer(b, _, _) if b.last_gpu_write_for_read() > completed => Some(b.clone()),
                _ => None,
            })
            .collect()
    }

    /// Everything the shader reads must be bound, with the types it declares. Returns the
    /// texture slots read with nothing bound or bound to a view of another type: they get a
    /// view of the declared type or a zero texture for this dispatch, as draws do
    /// (`Bindings::substitute_texture`; comparison slots a zero depth texture).
    fn check(&self, op: u16, sh: &Shader) -> Result<u128, ExecError> {
        let unbound = |what, slot: usize| ExecError::Unbound {
            op,
            what,
            slot: slot as u32,
        };
        let bad = |what| ExecError::BadValue { op, what };
        if let Some(n) = bits16(sh.cbuffers).find(|&n| matches!(self.cbs[n], Cb::None)) {
            return Err(unbound("constant buffer", n));
        }
        let mut substitute = 0u128;
        for &(n, ty) in &sh.texture_types {
            let n = n as usize;
            if self.srvs[n]
                .as_ref()
                .is_some_and(|t| t.texture_type() == ty)
            {
                continue;
            }
            let bit = 1u128 << n;
            if crate::bind::zero_texture_kind(sh, n).is_none() {
                return Err(match &self.srvs[n] {
                    None => unbound("texture", n),
                    Some(_) => bad("shader resource view type differs from the shader's"),
                });
            }
            substitute |= bit;
        }
        if let Some(n) = bits128(sh.textures & !self.srv_bound & !substitute).next() {
            return Err(unbound("texture", n));
        }
        // (a substituted slot gets a zero depth texture)
        for n in bits128(sh.depth_textures & !substitute) {
            if !self.srvs[n].as_ref().is_some_and(|t| t.format().is_depth()) {
                bind::note_non_depth(sh, n, self.srvs[n].as_deref());
                return Err(bad("comparison sampling of a non-depth texture"));
            }
        }
        for n in bits16(sh.comparison_samplers) {
            if !self.samplers[n].as_ref().is_some_and(|s| s.is_comparison()) {
                return Err(bad("comparison sampler slot without a comparison sampler"));
            }
        }
        bind::check_uavs(op, sh, &self.uavs)?;
        Ok(substitute)
    }

    /// Sends the pipeline and every dirty binding the shader uses. `hit`: a shader reporting a spent
    /// loop budget (`Shader::loop_hits`): the hit-word buffer and its word's GPU address, sent in
    /// the sizes table (`loophits`).
    #[allow(
        clippy::too_many_arguments,
        reason = "the dispatch's shader, pipeline and fallback bindings, each used once per dispatch"
    )]
    fn encode(
        &mut self,
        e: &mut ComputeEncoder,
        op: u16,
        sh: &Shader,
        p: &ComputePipeline,
        dev: &Device,
        dummy: &Buffer,
        default_sampler: &Sampler,
        mut ring: Option<Ring<'_>>,
        hit: Option<(&Buffer, u64)>,
    ) -> Result<(), ExecError> {
        let metal = |msg| ExecError::Metal { op, msg };
        let key = p as *const ComputePipeline as usize;
        if self.bound != key {
            e.set_pipeline(p);
            self.bound = key;
        }
        e.tag(sh.bytecode_hash());
        let grown = (0..CB_SLOTS)
            .filter(|&n| sh.cb_bytes[n] > self.cb_sent[n])
            .fold(0u16, |m, n| m | 1 << n);
        let external_padded = bits16(self.cb_padded)
            .filter(|&n| {
                n < CB_SLOTS && matches!(&self.cbs[n], Cb::Buffer(b, _, _) if b.is_cb_slab())
            })
            .fold(0u16, |m, n| m | 1 << n);
        let send = (self.dirty_cbs | grown | external_padded) & sh.cbuffers;
        for n in bits16(send) {
            let slot = CBUFFER_SLOT_BASE + n as u32;
            // The shader reads its declared size unchecked: shorter data is padded.
            let need = sh.cb_bytes[n] as usize;
            self.cb_sent[n] = match &self.cbs[n] {
                Cb::None => 0,
                Cb::Buffer(b, off, size) => {
                    let (cap, _) = bind::cb_bounds(b, *off, *size);
                    u32::try_from(cap.max(need as u64)).unwrap_or(u32::MAX)
                }
                Cb::Bytes => self.cb_bytes[n].len().max(need) as u32,
            };
            match &self.cbs[n] {
                Cb::None => {
                    self.cb_padded &= !(1 << n);
                }
                Cb::Buffer(b, off, size) if bind::cb_bounds(b, *off, *size).0 >= need as u64 => {
                    self.cb_padded &= !(1 << n);
                    e.set_buffer(slot, &b.buffer, *off as usize)
                        .map_err(metal)?;
                }
                Cb::Buffer(b, off, size) => {
                    // padded on the CPU: its updates are never blits from now on
                    b.mark_cpu_read();
                    self.cb_padded |= 1 << n;
                    let avail = b.len.saturating_sub(u64::from(*off));
                    let (_, data_len) = bind::cb_bounds(b, *off, *size);
                    let data_len = data_len as usize;
                    // SAFETY: `off < b.len` and `data_len <= avail`. Raw pointer only (no
                    // `&[u8]` over producer slab memory where another thread may write a
                    // disjoint sub-range).
                    let src_ptr = unsafe { b.buffer.contents().add(*off as usize) };
                    self.cb_pad_binds += 1;
                    self.cb_pad_bytes += need as u64;
                    if !(b.is_cb_slab() && *size > 0 && u64::from(*size) < avail) {
                        bind::want_grow(&mut self.cb_grow, b, *off, need);
                    }
                    if need > 4096
                        && let Some((r, (encoding, completed))) = &mut ring
                    {
                        // SAFETY: `src_ptr..src_ptr + data_len` lies within `b.buffer`, disjoint
                        // from the transient upload ring.
                        let (buf, ring_off) = unsafe {
                            r.upload_padded_raw(dev, src_ptr, data_len, need, *encoding, *completed)
                        }
                        .map_err(metal)?;
                        e.set_buffer(slot, &buf, ring_off).map_err(metal)?;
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
                        bytes(e, dev, slot, &self.scratch, op, &mut ring)?;
                    }
                }
                Cb::Bytes => {
                    self.cb_padded &= !(1 << n);
                    let v = &mut self.cb_bytes[n];
                    if v.len() < need {
                        v.resize(need, 0);
                    }
                    bytes(e, dev, slot, v, op, &mut ring)?;
                }
            }
        }
        self.dirty_cbs &= !send;
        let send = self.dirty_srvs & sh.textures;
        for n in bits128(send) {
            if let Some(t) = &self.srvs[n] {
                e.set_texture(n as u32, t);
            }
        }
        self.dirty_srvs &= !send;
        let send = self.dirty_samplers & sh.samplers;
        for n in bits16(send) {
            e.set_sampler(
                n as u32,
                self.samplers[n].as_deref().unwrap_or(default_sampler),
            );
        }
        self.dirty_samplers &= !send;
        // SRV buffers: sent with the UAVs (a shader change sets dirty_uavs) or when their
        // SRV slots changed
        let srv_buffer_bits = sh
            .srv_buffers
            .iter()
            .fold(0u128, |m, &(n, _)| m | 1u128 << n);
        // (a shader change sets dirty_uavs, so changes before it need no tracking)
        if self.srv_changed & srv_buffer_bits != 0 {
            self.dirty_uavs = true;
        }
        self.srv_changed = 0;
        if self.dirty_uavs {
            for &(n, slot) in &sh.srv_buffers {
                match bind::srv_buffer(&self.srvs, n) {
                    Some((b, off, _)) => e.set_buffer(u32::from(slot), b, off),
                    None => e.set_buffer(u32::from(slot), dummy, 0),
                }
                .map_err(metal)?;
            }
            for &(n, kind) in &sh.uavs {
                let u = self.uavs[n as usize].as_ref();
                match kind {
                    UavSlotKind::Words => {
                        let slot = UAV_BUFFER_SLOT_BASE + u32::from(n);
                        match u.and_then(|u| u.words.as_ref()) {
                            Some((b, off, _)) => {
                                // declared written: the render stage's measured hazard,
                                // kept the same here (the
                                // binding retains it for the encoder)
                                e.use_resources(&[b.buffer.raw()], true);
                                e.set_buffer(slot, &b.buffer, *off as usize)
                            }
                            None => e.set_buffer(slot, dummy, 0),
                        }
                        .map_err(metal)?;
                    }
                    UavSlotKind::Typed(..) => {
                        if let Some(t) = u.and_then(|u| u.texture.as_ref()) {
                            e.set_texture(bind::uav_texture_slot(n), t);
                            // as the buffer case, with the parent of a view
                            let parent = u.and_then(|u| u.parent.as_ref());
                            let ids = [t.raw(), parent.map_or(t.raw(), |p| p.raw())];
                            e.use_resources(&ids[..1 + usize::from(parent.is_some())], true);
                        }
                    }
                }
            }
            // append / consume counters: the view's app counter, else the slot's scratch
            // word (bind::COUNTER_SCRATCH: an unattached counter's value is undefined in
            // D3D12; never the dummy's zeros, which other slots read)
            for n in (0..8u8).filter(|n| sh.uav_counters & (1 << n) != 0) {
                let slot = UAV_COUNTER_SLOT_BASE + u32::from(n);
                match self.uavs[n as usize]
                    .as_ref()
                    .and_then(|u| u.counter.as_ref())
                {
                    Some(c) => e.set_buffer(slot, &c.buf.buffer, c.offset as usize),
                    None => e.set_buffer(slot, dummy, bind::counter_scratch(n)),
                }
                .map_err(metal)?;
            }
            if sh.uav_sizes {
                let sizes = bind::buffer_sizes(&self.uavs, &sh.srv_buffers, &self.srvs);
                match hit {
                    // the kernel reaches its hit word through the table: resident for this
                    // encoder (a new encoder sets dirty_uavs, so the table and this go again)
                    Some((b, addr)) => {
                        e.use_resources(&[b.raw()], true);
                        e.set_bytes(UAV_SIZES_SLOT, &crate::loophits::table(&sizes, addr))
                    }
                    None => e.set_bytes(UAV_SIZES_SLOT, &sizes),
                }
                .map_err(metal)?;
            }
            self.dirty_uavs = false;
        }
        Ok(())
    }

    /// Records that the dispatch about to run writes the bound UAV buffers.
    fn mark_writes(&self, sh: &Shader, serial: u64) {
        for &(n, _) in &sh.uavs {
            let u = self.uavs[n as usize].as_ref();
            if let Some((b, _, _)) = u.and_then(|u| u.words.as_ref()) {
                b.gpu_writes(serial);
            }
            if sh.uav_counters & 1u8.checked_shl(u32::from(n)).unwrap_or(0) != 0
                && let Some(c) = u.and_then(|u| u.counter.as_ref())
            {
                c.buf.gpu_writes(serial);
            }
        }
    }
}

/// The executor's upload ring with the serial being encoded and the last completed one
/// (`VMMATE_EXEC_UPLOAD_ZC`: constants over 4 KiB go there).
pub(crate) type Ring<'a> = (&'a mut crate::ring::Transient, (u64, u64));

/// Constant data: inline up to setBytes' 4 KiB, else from the upload ring when given, else
/// a new buffer (retained by the command buffer until the GPU is done).
fn bytes(
    e: &mut ComputeEncoder,
    dev: &Device,
    slot: u32,
    data: &[u8],
    op: u16,
    ring: &mut Option<Ring<'_>>,
) -> Result<(), ExecError> {
    let metal = |msg| ExecError::Metal { op, msg };
    if data.len() <= 4096 {
        return e.set_bytes(slot, data).map_err(metal);
    }
    if let Some((r, (encoding, completed))) = ring {
        let (b, off) = r.upload(dev, data, *encoding, *completed).map_err(metal)?;
        return e.set_buffer(slot, &b, off).map_err(metal);
    }
    let b = dev.new_buffer_with_bytes(data).map_err(metal)?;
    e.set_buffer(slot, &b, 0).map_err(metal)
}

/// Helper kernels of the executor itself.
pub(crate) struct Kernels {
    /// UAV buffer clears (crates/vmmate-gpuclear).
    clear: ComputePipeline,
    clamp: ComputePipeline,
    /// `clamp` with D3D12 ExecuteIndirect's count gate.
    clamp_counted: ComputePipeline,
    clamp_mesh: ComputePipeline,
    /// Scratch slots (16 bytes each) for clamped indirect dispatch and mesh grid arguments.
    args: Buffer,
    next: usize,
    /// Indirect mesh grids the clamp kernel zeroed (one atomic uint the GPU adds to).
    mesh_drops: Buffer,
    /// The batch (its encoding serial) whose prologue holds mesh grid clamps, and how many:
    /// they all run before the batch's draws read their slots, so they never wrap the ring.
    hoisted: (u64, usize),
}

const ARG_SLOTS: usize = 256;

const KERNELS: &str = "#include <metal_stdlib>
using namespace metal;
// DispatchIndirect: D3D drops a dispatch with more than 65535 groups in a dimension.
kernel void vmm_clamp_groups(device const uint *src [[buffer(0)]], device uint *dst [[buffer(1)]]) {
    uint3 g = uint3(src[0], src[1], src[2]);
    bool ok = all(g <= uint3(65535u));
    dst[0] = ok ? g.x : 0u;
    dst[1] = ok ? g.y : 0u;
    dst[2] = ok ? g.z : 0u;
}
// D3D12 ExecuteIndirect's gate: as vmm_clamp_groups, and no groups when the command's
// position is not below the count (gate.x set; vmmate_gpucmd::indirect::counted_in) or its
// groups pass the work cap (gate.z, 0: none; within_work). gate.y: the position.
kernel void vmm_clamp_groups_counted(device const uint *src [[buffer(0)]], device uint *dst [[buffer(1)]],
                                     device const uint *cnt [[buffer(2)]], constant uint3 &gate [[buffer(3)]],
                                     device atomic_uint *drops [[buffer(4)]]) {
    uint3 g = uint3(src[0], src[1], src[2]);
    bool counted_in = gate.x == 0u || gate.y < cnt[0];
    bool within = gate.z == 0u || ulong(g.x) * ulong(g.y) * ulong(g.z) <= ulong(gate.z);
    bool ok = all(g <= uint3(65535u)) && counted_in && within;
    if (!within && counted_in && all(g <= uint3(65535u))) {
        atomic_fetch_add_explicit(drops, 1u, memory_order_relaxed);
    }
    dst[0] = ok ? g.x : 0u;
    dst[1] = ok ? g.y : 0u;
    dst[2] = ok ? g.z : 0u;
}
// DispatchMesh indirect: D3D allows 65535 groups per dimension and 2^22 in all, Metal draws
// nothing past 2^21 (mtl12): such grids become 0 and are counted.
kernel void vmm_clamp_mesh(device const uint *src [[buffer(0)]], device uint *dst [[buffer(1)]],
                           device atomic_uint *drops [[buffer(2)]]) {
    uint3 g = uint3(src[0], src[1], src[2]);
    bool ok = all(g <= uint3(65535u)) && ulong(g.x) * ulong(g.y) * ulong(g.z) <= (1ul << 21);
    dst[0] = ok ? g.x : 0u;
    dst[1] = ok ? g.y : 0u;
    dst[2] = ok ? g.z : 0u;
    if (!ok) atomic_fetch_add_explicit(drops, 1u, memory_order_relaxed);
}
";

impl Kernels {
    fn new(dev: &Device) -> Result<Kernels, String> {
        let _pool = vmmate_metal::Pool::new();
        let lib = dev.compile(KERNELS)?;
        let clear = dev.compile(&vmmate_gpuclear::metal::SOURCE.to_string_lossy())?;
        Ok(Kernels {
            clear: dev.new_compute_pipeline(
                &clear.function(&vmmate_gpuclear::metal::KERNEL.to_string_lossy())?,
            )?,
            clamp: dev.new_compute_pipeline(&lib.function("vmm_clamp_groups")?)?,
            clamp_counted: dev.new_compute_pipeline(&lib.function("vmm_clamp_groups_counted")?)?,
            clamp_mesh: dev.new_compute_pipeline(&lib.function("vmm_clamp_mesh")?)?,
            args: dev.new_buffer(ARG_SLOTS * 16)?,
            next: 0,
            mesh_drops: dev.new_buffer_with_bytes(&[0; 16])?,
            hoisted: (0, 0),
        })
    }

    /// The scratch slots' buffer.
    pub(crate) fn args(&self) -> &Buffer {
        &self.args
    }

    /// Whether one more mesh grid clamp may go into the prologue of the batch with encoding
    /// serial `serial`; reserves its slot when it may.
    pub(crate) fn reserve_hoisted(&mut self, serial: u64) -> bool {
        if self.hoisted.0 != serial {
            self.hoisted = (serial, 0);
        }
        let room = self.hoisted.1 < ARG_SLOTS;
        self.hoisted.1 += usize::from(room);
        room
    }

    /// Encodes the clamp of the indirect mesh grid at `offset` of `src` (3 uints) on `e`:
    /// returns the offset in [`Kernels::args`] of the grid to draw.
    pub(crate) fn clamp_mesh(
        &mut self,
        e: &mut vmmate_metal::ComputeEncoder,
        src: &Buffer,
        offset: usize,
    ) -> Result<usize, String> {
        let slot = self.next * 16;
        self.next = (self.next + 1) % ARG_SLOTS;
        e.set_pipeline(&self.clamp_mesh);
        e.set_buffer(0, src, offset)?;
        e.set_buffer(1, &self.args, slot)?;
        e.set_buffer(2, &self.mesh_drops, 0)?;
        e.dispatch((1, 1, 1), (1, 1, 1));
        Ok(slot)
    }

    /// Indirect mesh grids zeroed so far (by command buffers that completed; later ones may
    /// still add).
    pub(crate) fn mesh_drops(&self) -> u64 {
        // SAFETY: a live shared-storage buffer of 16 bytes, page aligned; the GPU only adds
        // to it atomically and no CPU code writes it.
        let n =
            unsafe { std::sync::atomic::AtomicU32::from_ptr(self.mesh_drops.contents().cast()) };
        u64::from(n.load(std::sync::atomic::Ordering::Relaxed))
    }
}

impl Executor {
    /// Makes `b`'s CPU-visible contents current: waits for the GPU when work that writes
    /// it has not completed yet (commits the batch first if that work is in it). `cause`:
    /// why the caller reads it (a `Draw` whose buffer a busy-GPU copy wrote counts as
    /// `DrawCopy`).
    pub(crate) fn cpu_current(
        &mut self,
        op: u16,
        b: &Buf,
        cause: crate::SyncCause,
    ) -> Result<(), ExecError> {
        let w = b.last_gpu_write_for_read();
        if w <= self.completed {
            return Ok(());
        }
        self.retire();
        if w > self.completed {
            let cause = if cause == crate::SyncCause::Draw && b.last_write_was_blit() {
                crate::SyncCause::DrawCopy
            } else {
                cause
            };
            self.sync(op, cause)?;
            self.stats.gpu_write_syncs += 1;
        }
        Ok(())
    }

    /// Serial of the command buffer being encoded (signalled when it completes).
    pub(crate) fn encoding_serial(&self) -> u64 {
        self.serial + 1
    }

    pub(crate) fn kernels(&mut self, op: u16) -> Result<&mut Kernels, ExecError> {
        if self.kernels.is_none() {
            let k = Kernels::new(&self.device).map_err(|msg| ExecError::Metal { op, msg })?;
            self.kernels = Some(k);
        }
        Ok(self.kernels.as_mut().expect("built above"))
    }

    /// The 1.3 commands.
    pub(crate) fn exec_compute(&mut self, cmd: Ext<'_>) -> Result<(), ExecError> {
        let op = cmd.opcode();
        match cmd {
            Ext::CreateUnorderedAccessView { id, desc } => self.create_uav(op, id, &desc),
            Ext::SetComputeShader { shader } => {
                let s = match shader {
                    0 => Ok(None),
                    id => match self.objects.get(&id) {
                        Some(Object::Shader(c)) if c.stage() == ShaderStage::Compute => {
                            c.get().map(Some)
                        }
                        Some(_) => Err(ExecError::WrongKind {
                            op,
                            id,
                            expected: "compute shader",
                        }),
                        None => Err(ExecError::UnknownId { op, id }),
                    },
                };
                // Never dispatch a stale shader after a bad SetComputeShader.
                self.compute.set_shader(s.as_ref().ok().cloned().flatten());
                s.map(|_| ())
            }
            Ext::SetUnorderedAccessViews {
                stage,
                start_slot,
                views,
                counts,
            } => self.set_uavs(op, stage, start_slot, views, counts),
            Ext::Dispatch { x, y, z } => self.dispatch(op, Groups::Direct(x, y, z)),
            Ext::DispatchIndirect { buffer, offset } => {
                let Ok(gate) = self.take_gate() else {
                    return Ok(());
                };
                let b = self.buffer(op, buffer)?;
                if u64::from(offset) + 12 > b.len {
                    return Err(ExecError::OutOfRange {
                        op,
                        what: "indirect arguments",
                        slot: 0,
                    });
                }
                // a D3D12 ExecuteIndirect call's command: its record's root arguments bound
                if !self.call_record(op, gate.as_ref().map(|g| g.index), &b, offset, 12)? {
                    return Ok(());
                }
                // (placed buffers: tracked heaps order the clamp kernel like any buffer)
                if b.heap.is_some()
                    || gate
                        .as_ref()
                        .is_some_and(crate::exec::indirect::Gate::placed)
                {
                    self.stats.indirect_placed += 1;
                }
                if gate.as_ref().is_some_and(|g| g.count.is_some()) {
                    self.stats.indirect_gated += 1;
                }
                self.dispatch(op, Groups::Indirect(b, offset, gate))
            }
            Ext::ClearUnorderedAccessView {
                view,
                float,
                values,
            } => self.clear_uav(op, view, float, values),
            Ext::UavCounter {
                view,
                buffer,
                offset,
            } => self.uav_counter(op, view, buffer, offset),
            Ext::CopyStructureCount { dst, offset, view } => {
                let (counter, gpu) = match self.object(op, view)? {
                    // the bound counter's order (Uav::bind): app memory, else the view's own
                    Object::Uav(u) => (
                        u.counter,
                        u.ext_counter.clone().or_else(|| u.own_counter.clone()),
                    ),
                    _ => {
                        return Err(ExecError::WrongKind {
                            op,
                            id: view,
                            expected: "unordered access view",
                        });
                    }
                };
                let b = self.buffer(op, dst)?;
                // D3D11: DstAlignedByteOffset is a multiple of 4
                if !offset.is_multiple_of(4) {
                    return Err(ExecError::BadValue {
                        op,
                        what: "structure count offset not 4-byte aligned",
                    });
                }
                if u64::from(offset) + 4 > b.len {
                    return Err(ExecError::BadValue {
                        op,
                        what: "structure count offset outside the buffer",
                    });
                }
                match gpu {
                    Some(c) => self.copy_buffer(
                        op,
                        (dst, &b, u64::from(offset)),
                        &c.buf,
                        c.offset..c.offset + 4,
                    ),
                    None => {
                        self.update_buffer(op, dst, &b, offset as usize, &counter.to_le_bytes())
                    }
                }
            }
            _ => Err(ExecError::Unsupported {
                op,
                what: "not a compute command",
            }),
        }
    }

    /// SetConstantBuffer / SetConstantBytes / SetShaderResources / SetSamplers of the
    /// compute stage.
    pub(crate) fn cs_set_cb(&mut self, slot: usize, cb: Cb) {
        self.compute.set_cb(slot, cb);
    }

    pub(crate) fn cs_set_cb_bytes(&mut self, slot: usize, bytes: &[u8]) {
        self.compute.set_cb_bytes(slot, bytes);
    }

    pub(crate) fn cs_set_srv(&mut self, slot: usize, t: Option<Arc<Texture>>) {
        self.compute.set_srv(slot, t);
    }

    pub(crate) fn cs_set_sampler(&mut self, slot: usize, s: Option<Arc<Sampler>>) {
        self.compute.set_sampler(slot, s);
    }

    pub(crate) fn cs_replace_buffer(&mut self, old: &Arc<Buf>, new: &Arc<Buf>) {
        self.compute.replace_buffer(old, new);
    }

    pub(crate) fn cs_replace_texture(&mut self, old: &Arc<Texture>, new: &Arc<Texture>) {
        self.compute.replace_texture(old, new);
    }

    /// `Ext::UavCounter` (1.18): UAV `view`'s counter is 4 bytes of buffer `buffer` at byte
    /// `offset` (0 detaches). Checked: a buffer view, a 4-aligned offset whose word lies
    /// inside the buffer. The buffer is pinned while the view or a binding holds the counter
    /// (`bind::CounterPin`): re-attaching drops the old one's pin.
    fn uav_counter(
        &mut self,
        op: u16,
        view: u32,
        buffer: u32,
        offset: u32,
    ) -> Result<(), ExecError> {
        let counter = if buffer == 0 {
            None
        } else {
            let b = self.buffer(op, buffer)?;
            if !offset.is_multiple_of(4) || u64::from(offset) + 4 > b.len {
                return Err(ExecError::BadValue {
                    op,
                    what: "UAV counter offset unaligned or outside its buffer",
                });
            }
            Some(bind::CounterPin::new(b, u64::from(offset)))
        };
        match self.objects.get_mut(&view) {
            Some(Object::Uav(u)) if matches!(u.target, UavTarget::Buffer { .. }) => {
                u.ext_counter = counter;
                Ok(())
            }
            Some(_) => Err(ExecError::WrongKind {
                op,
                id: view,
                expected: "buffer unordered access view",
            }),
            None => Err(ExecError::UnknownId { op, id: view }),
        }
    }

    fn set_uavs(
        &mut self,
        op: u16,
        stage: ShaderStage,
        start: u32,
        views: List<'_, u32>,
        counts: List<'_, u32>,
    ) -> Result<(), ExecError> {
        if !matches!(stage, ShaderStage::Compute | ShaderStage::Pixel) {
            return Err(ExecError::BadValue {
                op,
                what: "UAV stage",
            });
        }
        // Pixel-shader UAVs are not tracked by `passes`: nothing more is hoisted.
        if stage == ShaderStage::Pixel && views.iter().any(|id| id != 0) {
            self.batch.opaque = true;
        }
        let mut result = Ok(());
        let mut initial = Vec::new();
        for (i, id) in views.iter().enumerate() {
            // start + count <= 8, checked by the decoder
            let slot = start as usize + i;
            let count = counts.iter().nth(i).unwrap_or(u32::MAX);
            let b = match (id, self.objects.get_mut(&id)) {
                (0, _) => None,
                (_, Some(Object::Uav(u))) => {
                    if count != u32::MAX {
                        u.counter = count;
                        if u.ext_counter.is_none()
                            && let Some(c) = &u.own_counter
                        {
                            initial.push((c.clone(), count));
                        }
                    }
                    Some(u.bind())
                }
                // A bad id unbinds its slot (never write through a stale view) and is
                // reported; the other slots still bind.
                (id, Some(_)) => {
                    result = Err(ExecError::WrongKind {
                        op,
                        id,
                        expected: "unordered access view",
                    });
                    None
                }
                (id, None) => {
                    result = Err(ExecError::UnknownId { op, id });
                    None
                }
            };
            match stage {
                ShaderStage::Compute => self.compute.set_uav(slot, b),
                _ => self.bind.set_uav(slot, b),
            }
        }
        // the initial counts land after the GPU work encoded so far (an ordered blit when
        // it is pending; the word's buffer is pinned, never renamed)
        for (c, count) in initial {
            self.update_buffer(op, 0, &c.buf, c.offset as usize, &count.to_le_bytes())?;
        }
        result
    }

    /// CreateUnorderedAccessView: buffer views (typed, raw, structured) and texture mip
    /// levels (1D/2D as 2D, their arrays, whole-depth 3D).
    fn create_uav(&mut self, op: u16, id: u32, d: &UavDesc) -> Result<(), ExecError> {
        let bad = |what| ExecError::BadValue { op, what };
        let unsupported = |what| ExecError::Unsupported { op, what };
        self.fresh(op, id)?;
        let usage = TextureUsage::SHADER_READ | TextureUsage::SHADER_WRITE;
        let mut own_counter = None;
        let target = match self.object(op, d.resource)? {
            Object::Buffer(b) => {
                let b = b.clone();
                if d.dimension != DIM_BUFFER {
                    return Err(bad("UAV dimension of a buffer"));
                }
                let (element, typed) = if d.flags & UAV_FLAG_RAW != 0 {
                    if d.format != dxgi::R32_TYPELESS {
                        return Err(bad("raw UAV format (must be R32_TYPELESS)"));
                    }
                    (4, None)
                } else if d.format == dxgi::UNKNOWN {
                    if b.stride == 0 || !b.stride.is_multiple_of(4) {
                        return Err(bad("structured UAV of a buffer without a 4-byte stride"));
                    }
                    (b.stride, None)
                } else {
                    let f = pixel_format(d.format).ok_or(ExecError::UnsupportedFormat {
                        op,
                        format: d.format,
                    })?;
                    if f.is_depth() {
                        return Err(bad("depth format UAV"));
                    }
                    (f.bytes_per_pixel() as u32, Some(f))
                };
                let offset = u64::from(d.first) * u64::from(element);
                let size = u64::from(d.count) * u64::from(element);
                if d.count == 0 || offset + size > b.len {
                    return Err(bad("UAV range outside the buffer"));
                }
                let (typed, addr_fmt) = match typed {
                    None => (None, 0),
                    Some(f) => {
                        let (t, a) = self
                            .typed_buffer_view(&b, d.format, Some(f), offset, d.count, usage)
                            .ok_or_else(|| {
                                unsupported("typed buffer UAV (offset not 16-byte aligned)")
                            })?;
                        (Some(t), a)
                    }
                };
                b.pin();
                if d.flags & UAV_FLAG_APPEND_COUNTER != 0
                    && typed.is_none()
                    && crate::shader::dxbc_next()
                {
                    let w = self
                        .device
                        .new_buffer_with_bytes(&[0; 4])
                        .map_err(|msg| ExecError::Metal { op, msg })?;
                    own_counter = Some(bind::CounterPin::new(Arc::new(Buf::new(w, 4, 0)), 0));
                }
                UavTarget::Buffer {
                    buf: b,
                    offset,
                    size,
                    typed,
                    addr_fmt,
                }
            }
            Object::Texture(t, _) => {
                let mut tex = t.clone();
                if !tex.usage().contains(TextureUsage::SHADER_WRITE) {
                    return Err(bad("UAV of a texture without D3D11_BIND_UNORDERED_ACCESS"));
                }
                if tex.format().is_depth() || tex.samples() > 1 {
                    return Err(bad("UAV of a depth or multisampled texture"));
                }
                let format = match d.format {
                    dxgi::UNKNOWN => tex.format(),
                    f => pixel_format(f).ok_or(ExecError::UnsupportedFormat { op, format: f })?,
                };
                if d.mip >= tex.levels() {
                    return Err(bad("UAV mip slice"));
                }
                let levels = d.mip..d.mip + 1;
                let source = tex.texture_type();
                let all = tex.slices();
                let range = |first: u32, n: u32| {
                    let n = if n == u32::MAX {
                        all.saturating_sub(first)
                    } else {
                        n
                    };
                    match first.checked_add(n) {
                        Some(end) if n > 0 && end <= all => Ok(first..end),
                        _ => Err(bad("UAV array range")),
                    }
                };
                // D3D11_UAV_DIMENSION: TEXTURE1D 2, TEXTURE1DARRAY 3, TEXTURE2D 4,
                // TEXTURE2DARRAY 5, TEXTURE3D 8 (1D textures are 2D of height 1).
                let flat = matches!(
                    source,
                    TextureType::D2
                        | TextureType::D2Array
                        | TextureType::Cube
                        | TextureType::CubeArray
                );
                let mut layers = Layers::SINGLE;
                let (ty, slices) = match d.dimension {
                    2 | 4 if flat => (TextureType::D2, 0..1),
                    3 | 5 if flat => {
                        let s = range(d.first, d.count)?;
                        layers.count = s.end - s.start;
                        (TextureType::D2Array, s)
                    }
                    8 if source == TextureType::D3 => {
                        let depth = tex.level_extent(d.mip).2;
                        if d.first != 0 || (d.count != u32::MAX && d.count != depth) {
                            return Err(unsupported("3D UAVs of part of the depth"));
                        }
                        layers.count = depth;
                        (TextureType::D3, 0..1)
                    }
                    _ => return Err(bad("UAV dimension does not match the texture")),
                };
                // a 2D view of a non-array texture has no slice to pick
                let slices = if source == TextureType::D2 {
                    0..1
                } else {
                    slices
                };
                if format != tex.format()
                    && !tex.usage().contains(TextureUsage::PIXEL_FORMAT_VIEW)
                    && format.bytes_per_pixel() == tex.format().bytes_per_pixel()
                {
                    tex = self.upgrade_texture(op, d.resource)?;
                }
                let whole = format == tex.format()
                    && ty == tex.texture_type()
                    && levels == (0..tex.levels())
                    && slices == (0..all);
                let spec = (!whole).then_some(ViewSpec {
                    format,
                    ty,
                    levels,
                    slices,
                    swizzle: vmmate_metal::NO_SWIZZLE,
                });
                let view = match &spec {
                    None => tex.clone(),
                    Some(s) => Arc::new(
                        tex.view(s.format, s.ty, s.levels.clone(), s.slices.clone())
                            .map_err(|_| bad("UAV type, range or format"))?,
                    ),
                };
                UavTarget::Texture(View {
                    kind: ViewKind::ShaderResource,
                    resource: d.resource,
                    texture: view,
                    parent: tex,
                    spec,
                    layers,
                    depth_unorm: 0,
                    addr: None,
                })
            }
            _ => {
                return Err(ExecError::WrongKind {
                    op,
                    id: d.resource,
                    expected: "buffer or texture",
                });
            }
        };
        self.layer_zc.note_view(d.resource, id);
        self.objects.insert(
            id,
            Object::Uav(Uav {
                target,
                resource: d.resource,
                counter: 0,
                ext_counter: None,
                own_counter,
            }),
        );
        self.n12_view(id, d.resource);
        Ok(())
    }

    /// A shader resource view of a buffer (D3D11_SRV_DIMENSION_BUFFER / BUFFEREX): a
    /// texture buffer over the elements `first..first + count` (`mip`/`mip_levels` on the
    /// wire). Typed views read texels of the view format; R32_TYPELESS (raw) and UNKNOWN
    /// (structured, the buffer's stride) views read R32Uint words.
    pub(crate) fn buffer_srv(
        &self,
        op: u16,
        b: &Arc<Buf>,
        format: u32,
        first: u32,
        count: u32,
    ) -> Result<(Arc<Texture>, u32), ExecError> {
        let bad = |what| ExecError::BadValue { op, what };
        if let Some(r) = self.typed_srv_address(op, b, format, first, count) {
            return r;
        }
        let (f, element, texels) = match format {
            dxgi::R32_TYPELESS => (vmmate_metal::PixelFormat::R32Uint, 4u64, count),
            dxgi::UNKNOWN => {
                if b.stride == 0 || !b.stride.is_multiple_of(4) {
                    return Err(bad("structured view of a buffer without a 4-byte stride"));
                }
                let words = u64::from(count) * u64::from(b.stride / 4);
                let words = u32::try_from(words).map_err(|_| bad("buffer view range"))?;
                (
                    vmmate_metal::PixelFormat::R32Uint,
                    u64::from(b.stride),
                    words,
                )
            }
            f => {
                let p = pixel_format(f).ok_or(ExecError::UnsupportedFormat { op, format: f })?;
                if p.is_depth() {
                    return Err(bad("depth format buffer view"));
                }
                (p, p.bytes_per_pixel() as u64, count)
            }
        };
        let offset = u64::from(first) * element;
        let elements = u64::from(texels) * f.bytes_per_pixel() as u64;
        if texels == 0 || offset + elements > b.len {
            return Err(bad("buffer view range"));
        }
        let typed = !matches!(format, dxgi::R32_TYPELESS | dxgi::UNKNOWN);
        let (t, addr_fmt) = if typed {
            self.typed_buffer_view(
                b,
                format,
                Some(f),
                offset,
                texels,
                TextureUsage::SHADER_READ,
            )
        } else {
            b.buffer
                .texture_view(
                    &self.device,
                    f,
                    offset as usize,
                    texels,
                    TextureUsage::SHADER_READ,
                )
                .ok()
                .map(|t| (Arc::new(t), 0))
        }
        .ok_or(ExecError::Unsupported {
            op,
            what: "buffer view (offset not 16-byte aligned)",
        })?;
        b.pin();
        Ok((t, addr_fmt))
    }

    /// A typed SRV whose DXGI format has no Metal pixel format but an address-path decode
    /// (R32G32B32_*: 12-byte texels): the zero texel plus the format (None: not such a view).
    fn typed_srv_address(
        &self,
        op: u16,
        b: &Arc<Buf>,
        format: u32,
        first: u32,
        count: u32,
    ) -> Option<Result<(Arc<Texture>, u32), ExecError>> {
        if pixel_format(format).is_some()
            || !vmmate_dxil::msl::TYPED_ADDRESS_FORMATS.contains(&format)
        {
            return None;
        }
        // R32G32B32_FLOAT / UINT / SINT (6, 7, 8): the only address formats without a Metal
        // pixel format
        if !(6..=8).contains(&format) {
            return None;
        }
        let bpp = 12u64;
        let offset = u64::from(first) * bpp;
        if count == 0 || offset + u64::from(count) * bpp > b.len {
            return Some(Err(ExecError::BadValue {
                op,
                what: "buffer view range",
            }));
        }
        let r = self
            .typed_buffer_view(b, format, None, offset, count, TextureUsage::SHADER_READ)
            .ok_or(ExecError::Unsupported {
                op,
                what: "buffer view format",
            });
        if r.is_ok() {
            b.pin();
        }
        Some(r)
    }

    /// A typed buffer view of `texels` texels of DXGI `dxgi` (Metal `f`, None: no Metal
    /// format) from byte `offset` of `b`: Metal's texture buffer when it can make one, else
    /// (over 2^28 texels, a misaligned offset, no Metal format, or
    /// [`Executor::force_typed_address_path`]) a zero texel of its own plus the DXGI format,
    /// which heap records carry so the shader decodes the texels at the view's address
    /// (docs/designs/b3-dx12-ue5.md §11.2 item 5). None: neither path.
    pub(crate) fn typed_buffer_view(
        &self,
        b: &Arc<Buf>,
        dxgi: u32,
        f: Option<vmmate_metal::PixelFormat>,
        offset: u64,
        texels: u32,
        usage: TextureUsage,
    ) -> Option<(Arc<Texture>, u32)> {
        if !self.typed_address_all
            && let Some(f) = f
            && let Ok(t) = b
                .buffer
                .texture_view(&self.device, f, offset as usize, texels, usage)
        {
            return Some((Arc::new(t), 0));
        }
        if !vmmate_dxil::msl::TYPED_ADDRESS_FORMATS.contains(&dxgi) {
            return None;
        }
        static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            eprintln!(
                "vmmate-gpu: a typed buffer view over 2^28 texels, misaligned or without a Metal format: heap records read it, a slot binding reads zeros"
            );
        }
        // the zero texel the slot model's bindings read (a documented gap there); one
        // buffer per view, so a slot-model write to it never shows in another view
        let zf = f.unwrap_or(match dxgi {
            7 => vmmate_metal::PixelFormat::Rgba32Uint, // R32G32B32_UINT
            8 => vmmate_metal::PixelFormat::Rgba32Sint, // R32G32B32_SINT
            _ => vmmate_metal::PixelFormat::Rgba32Float,
        });
        let zero = self.device.new_buffer_with_bytes(&[0u8; 16]).ok()?;
        let t = zero.texture_view(&self.device, zf, 0, 1, usage).ok()?;
        Some((Arc::new(t), dxgi))
    }

    fn dispatch(&mut self, op: u16, groups: Groups) -> Result<(), ExecError> {
        let sh = self
            .compute
            .shader
            .clone()
            .ok_or(ExecError::NoState { op })?;
        if let Groups::Direct(x, y, z) = groups
            && (x == 0 || y == 0 || z == 0)
        {
            return Ok(()); // D3D: nothing runs
        }
        if let Some(what) = sh.unsupported {
            return Err(ExecError::Unsupported { op, what });
        }
        let substitute = self.compute.check(op, &sh)?;
        let mut subs = Vec::new();
        for n in bits128(substitute) {
            let ty = sh
                .texture_types
                .iter()
                .find(|(r, _)| *r as usize == n)
                .map(|(_, t)| *t)
                .ok_or(ExecError::NoState { op })?;
            let bound = self.compute.srvs[n].clone();
            let t = self
                .bind
                .substitute_texture(op, &self.device, &sh, (n, ty), bound.as_ref())?;
            subs.push((n as u32, t));
        }
        if !subs.is_empty() {
            self.bind.srv_substitutions += 1;
        }
        let p = sh
            .compute_pipeline(&self.device)
            .map_err(ExecError::Pipeline)?;
        if let Some(r) = self.record.as_mut()
            && !sh.recorded.swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            r.compute(&sh);
        }
        let [tx, ty, tz] = sh.threads;
        if (tx * ty * tz) as usize > p.max_threads() {
            return Err(ExecError::Unsupported {
                op,
                what: "thread group larger than the compiled kernel allows",
            });
        }
        for b in self.compute.cpu_read_buffers(&sh, self.completed) {
            self.cpu_current(op, &b, crate::SyncCause::Draw)?;
        }
        // Indirect: clamp the GPU-side counts into a scratch slot (rebinds slots 0/1).
        let indirect = match &groups {
            Groups::Direct(..) => None,
            Groups::Indirect(b, offset, gate) => {
                let fresh = !self.cb.as_ref().is_some_and(|c| c.in_compute());
                if fresh {
                    self.compute.all_dirty();
                }
                let k = self.kernels(op)?;
                let slot = k.next * 16;
                k.next = (k.next + 1) % ARG_SLOTS;
                self.note_break(crate::tbdr::BreakCause::Compute);
                self.command_buffer();
                let (Some(cb), Some(k)) = (self.cb.as_mut(), self.kernels.as_ref()) else {
                    return Err(ExecError::NoPass { op });
                };
                let e = cb.compute();
                let metal = |msg| ExecError::Metal { op, msg };
                e.set_buffer(0, &b.buffer, *offset as usize)
                    .map_err(metal)?;
                e.set_buffer(1, &k.args, slot).map_err(metal)?;
                match gate {
                    None => e.set_pipeline(&k.clamp),
                    Some(g) => {
                        e.set_pipeline(&k.clamp_counted);
                        let (cb, co) = g.binding(&self.dummy);
                        e.set_buffer(2, cb, co).map_err(metal)?;
                        // (a constant uint3 takes 16 bytes)
                        let words = [u32::from(g.count.is_some()), g.index, g.work, 0];
                        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
                        e.set_bytes(3, &bytes).map_err(metal)?;
                        match self.indirect.drops.as_ref() {
                            Some(d) => e.set_buffer(4, d, 4),
                            None => e.set_buffer(4, &self.dummy, 0),
                        }
                        .map_err(metal)?;
                    }
                }
                e.dispatch((1, 1, 1), (1, 1, 1));
                self.compute.all_dirty();
                Some(slot)
            }
        };
        if !self.cb.as_ref().is_some_and(|c| c.in_compute()) {
            self.compute.all_dirty();
        }
        self.note_break(crate::tbdr::BreakCause::Compute);
        self.command_buffer();
        let serial = self.encoding_serial();
        if self.compute.has_cb_slab() {
            self.cb_slab_read_serial = self.cb_slab_read_serial.max(serial);
        }
        let zc = self.zc_on();
        let (Some(cb), sampler) = (self.cb.as_mut(), &self.bind.default_sampler) else {
            return Err(ExecError::NoPass { op });
        };
        let e = cb.compute();
        let ring = zc.then_some((&mut self.bind.ring, (serial, self.completed)));
        // the kernel finds its hit word's address in the sizes table, so it must take one
        debug_assert!(!sh.loop_hits || sh.uav_sizes, "loop_hits without uav_sizes");
        let hit = if sh.loop_hits {
            let w = self.loop_hits.word(&self.device, sh.sref);
            Some(w.map_err(|msg| ExecError::Metal { op, msg })?)
        } else {
            None
        };
        self.compute
            .encode(e, op, &sh, p, &self.device, &self.dummy, sampler, ring, hit)?;
        // heap ranges (protocol 1.19, `dheap`): the stage's heaps at buffer(29), their hazard
        // sets declared once per encoder
        if sh.heap_args {
            let ids = self.heaps.for_encoder(
                &[3],
                (true, self.compute.encoders),
                sh.heap_uavs,
                serial,
                &mut self.stats.heap_hazard_decls,
            );
            e.use_resources(&ids, sh.heap_uavs);
            let (args, dummy) = self.heaps.args(3, &self.dummy);
            if dummy {
                e.use_resources(&[self.dummy.raw()], false);
            }
            e.set_bytes(vmmate_dxil::msl::HEAP_ARGS_SLOT, &args)
                .map_err(|msg| ExecError::Metal { op, msg })?;
            self.compute.dirty_cbs |= 1 << 13;
            self.stats.heap_draws += 1;
        }
        for (n, t) in &subs {
            e.set_texture(*n, t);
        }
        // typed UAVs bound as views of an adaptable type (`bind::uav_adaptable`): a view of the
        // declared type, re-sent from the real bindings at the next dispatch
        let mut retyped = false;
        for &(n, kind) in &sh.uavs {
            if let UavSlotKind::Typed(ty, _) = kind
                && let Some(t) = self.compute.uavs[n as usize]
                    .as_ref()
                    .and_then(|u| u.texture.as_ref())
                && t.texture_type() != ty
                && let Some(v) = self.bind.adapt_uav(t, ty)
            {
                e.set_texture(bind::uav_texture_slot(n), &v);
                retyped = true;
            }
        }
        if retyped {
            self.compute.dirty_uavs = true;
        }
        // the real views are re-sent at the next dispatch (they may fit its shader)
        self.compute.dirty_srvs |= substitute;
        let threads = (tx, ty, tz);
        let direct = match groups {
            Groups::Direct(x, y, z) => Some((x, y, z)),
            Groups::Indirect(..) => None,
        };
        let cost = match groups {
            Groups::Direct(x, y, z) => crate::cbbudget::dispatch_cost(
                u64::from(x)
                    .saturating_mul(u64::from(y))
                    .saturating_mul(u64::from(z)),
            ),
            Groups::Indirect(..) => crate::cbbudget::UNIT_COST,
        };
        match (groups, indirect, self.kernels.as_ref()) {
            (Groups::Direct(x, y, z), _, _) => e.dispatch((x, y, z), threads),
            (Groups::Indirect(..), Some(slot), Some(k)) => e
                .dispatch_indirect(&k.args, slot, threads)
                .map_err(|msg| ExecError::Metal { op, msg })?,
            _ => return Err(ExecError::NoState { op }),
        }
        self.compute.mark_writes(&sh, serial);
        if self.dumping() {
            self.dump_dispatch(&sh, direct);
        }
        self.stats.dispatches += 1;
        if self.lanes_linked() {
            self.lane_dispatched();
        }
        self.cb_budget.note_work(cost);
        self.split_if_over();
        Ok(())
    }

    /// The frame dump's view of a dispatch just encoded (`dump`): its event, and in the
    /// dispatch window a copy of every UAV its shader declares. A copy ends the compute
    /// encoder (the next dispatch opens a new one and sends every binding again).
    fn dump_dispatch(&mut self, sh: &Shader, groups: Option<(u32, u32, u32)>) {
        let uavs: Vec<(u8, UavBind)> = sh
            .uavs
            .iter()
            .filter_map(|&(n, _)| self.compute.uavs[n as usize].clone().map(|u| (n, u)))
            .collect();
        let capture = self.dump.as_ref().is_some_and(|d| d.dispatch_captures());
        if capture {
            self.command_buffer();
        }
        // `what=srv`: the shader resource views it declares and the constant buffers it reads
        let inputs = self
            .dump
            .as_ref()
            .is_some_and(|d| d.dispatch_inputs())
            .then(|| crate::dump::Inputs {
                srvs: bits128(sh.textures)
                    .map(|n| (n as u8, self.compute.srvs[n].clone()))
                    .collect(),
                cbs: bits16(sh.cbuffers)
                    .filter(|&n| n < CB_SLOTS)
                    .map(|n| {
                        let len = u64::from(sh.cb_bytes[n]);
                        let c = match &self.compute.cbs[n] {
                            Cb::Buffer(b, off, size) => {
                                let clamped = if b.is_cb_slab() && *size > 0 {
                                    len.min(u64::from(*size))
                                } else {
                                    len
                                };
                                crate::dump::CbIn::Buffer(b.clone(), u64::from(*off), clamped)
                            }
                            Cb::Bytes => {
                                let b = &self.compute.cb_bytes[n];
                                crate::dump::CbIn::Bytes(b[..b.len().min(len as usize)].to_vec())
                            }
                            Cb::None => crate::dump::CbIn::Unbound,
                        };
                        (n as u8, c)
                    })
                    .collect(),
            });
        let cb = self.cb.as_mut().filter(|_| capture);
        if let Some(d) = self.dump.as_mut() {
            d.dispatch(
                &self.device,
                cb,
                sh.sref.hash,
                groups,
                &uavs,
                sh.heap_uavs,
                inputs,
            );
        }
    }

    fn clear_uav(
        &mut self,
        op: u16,
        view: u32,
        float: bool,
        values: [u32; 4],
    ) -> Result<(), ExecError> {
        let unsupported = |what| ExecError::Unsupported { op, what };
        let metal = |msg| ExecError::Metal { op, msg };
        enum Clear {
            Buffer(Arc<Buf>, ClearPlan),
            Pass(Arc<Texture>, Layers, [f64; 4]),
            Nothing,
        }
        let clear = match self.object(op, view)? {
            Object::Uav(u) => match &u.target {
                UavTarget::Buffer {
                    buf,
                    offset,
                    size,
                    typed,
                    ..
                } => {
                    let len = buf.buffer.len() as u64;
                    let plan = |format| {
                        let view = BufferView {
                            format,
                            offset: *offset,
                            len: *size,
                        };
                        let value = if float {
                            ClearValue::Float(values.map(f32::from_bits))
                        } else {
                            ClearValue::Uint(values)
                        };
                        vmmate_gpuclear::plan_clear(view, len, value)
                    };
                    let plan = match typed {
                        Some(t) => formats::buffer_view_formats(t.format())
                            .map(|f| plan(ViewFormat::Typed(f)))
                            .find(|p| !matches!(p, Err(ClearError::UnsupportedFormat(_))))
                            .unwrap_or(Err(ClearError::UnsupportedFormat(0))),
                        None => plan(ViewFormat::Raw),
                    };
                    match plan {
                        Ok(ClearPlan::Nothing) | Err(ClearError::FloatOnNonFloat) => Clear::Nothing,
                        Ok(p) => Clear::Buffer(buf.clone(), p),
                        Err(ClearError::UnsupportedFormat(_)) => {
                            return Err(unsupported("UAV clear of this format"));
                        }
                        Err(ClearError::OutOfBounds | ClearError::PartialElement) => {
                            return Err(unsupported("UAV clear past its buffer or element"));
                        }
                    }
                }
                UavTarget::Texture(v) => {
                    let f = v.texture.format();
                    if float && f.is_integer() {
                        Clear::Nothing
                    } else {
                        let c = formats::clear_color(f, values, float)
                            .ok_or(unsupported("UAV clear of this format"))?;
                        Clear::Pass(v.texture.clone(), v.layers, c)
                    }
                }
            },
            _ => {
                return Err(ExecError::WrongKind {
                    op,
                    id: view,
                    expected: "unordered access view",
                });
            }
        };
        match clear {
            Clear::Nothing => return Ok(()),
            Clear::Pass(texture, layers, color) => {
                // A one-attachment pass that only clears; the current pass (if any)
                // reopens with Load at its next draw.
                self.note_clear_break(crate::tbdr::FlushClass::Compute);
                self.tbdr.other_encoder();
                self.open(
                    &RenderPass::colors(&[Some(ColorTarget {
                        texture: &texture,
                        load: Load::Clear(color),
                        layers,
                    })]),
                    false,
                )
                .map_err(|e| metal(e.to_string()))?;
                self.end_encoder();
            }
            Clear::Buffer(buf, plan) => {
                let fill = matches!(plan, ClearPlan::Fill { .. });
                if !fill {
                    self.kernels(op)?;
                }
                let serial = self.encoding_serial();
                self.note_break(if fill {
                    crate::tbdr::BreakCause::CopyBlit
                } else {
                    crate::tbdr::BreakCause::Compute
                });
                self.command_buffer();
                let Some(cb) = self.cb.as_mut() else {
                    return Err(ExecError::NoPass { op });
                };
                // this crate's own encoders, so an untracked buffer keeps its order too
                if let ClearPlan::Fill { offset, len, byte } = plan {
                    cb.blit()
                        .fill_buffer(&buf.buffer, offset as usize, len as usize, byte)
                        .map_err(metal)?;
                } else {
                    let Some(k) = self.kernels.as_ref() else {
                        return Err(ExecError::NoPass { op });
                    };
                    let e = cb.compute();
                    e.set_pipeline(&k.clear);
                    for d in plan.dispatches() {
                        e.set_buffer(0, &buf.buffer, d.bind_offset as usize)
                            .map_err(metal)?;
                        let p = &d.params;
                        let params: Vec<u8> = (p.pattern.iter().flatten())
                            .chain([&p.lo, &p.hi])
                            .chain(&p.unused)
                            .flat_map(|w| w.to_le_bytes())
                            .collect();
                        e.set_bytes(1, &params).map_err(metal)?;
                        // the shader skips the threads past the end of the last group
                        e.dispatch((d.threads.div_ceil(64) as u32, 1, 1), (64, 1, 1));
                    }
                }
                self.stats.uav_clear_bytes += plan.cleared_bytes();
                self.compute.all_dirty();
                buf.gpu_writes(serial);
            }
        }
        self.stats.uav_clears += 1;
        Ok(())
    }
}
