//! Command submission: a long-lived queue, per-frame command buffers, render passes into
//! texture targets and draws. Nothing here allocates on the Rust heap; Objective-C
//! temporaries (pass descriptors) are drained by a local autorelease pool.

use crate::{
    Buffer, DepthStencilState, Device, Id, Pool, RenderPipeline, Sampler, Sel, Texture, description,
};
use crate::{release, retain};
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};

/// MTLSize, passed by value (mesh draws).
#[repr(C)]
#[derive(Clone, Copy)]
struct MtlSize([usize; 3]);

impl MtlSize {
    fn of(s: [u32; 3]) -> MtlSize {
        MtlSize(s.map(|v| v as usize))
    }
}

/// MTLPrimitiveType.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Primitive {
    Point = 0,
    Line = 1,
    LineStrip = 2,
    Triangle = 3,
    TriangleStrip = 4,
}

/// MTLIndexType.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum IndexType {
    U16 = 0,
    U32 = 1,
}

/// MTLCullMode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum CullMode {
    None = 0,
    Front = 1,
    Back = 2,
}

/// MTLWinding: which screen-space winding Metal treats as front-facing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum Winding {
    Clockwise = 0,
    CounterClockwise = 1,
}

/// MTLTriangleFillMode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum FillMode {
    Fill = 0,
    /// Wireframe: triangle edges as lines.
    Lines = 1,
}

/// MTLDepthClipMode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum DepthClip {
    Clip = 0,
    /// Clamp depth to the viewport range instead of clipping (D3D DepthClipEnable FALSE).
    Clamp = 1,
}

/// What an attachment holds at the start of a pass (`T`: the clear value: RGBA for
/// colour, depth, stencil).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Load<T = [f64; 4]> {
    /// Keep the texture's contents.
    Load,
    /// Clear to a value.
    Clear(T),
    /// Contents undefined (the pass overwrites every pixel).
    DontCare,
}

impl<T> Load<T> {
    /// MTLLoadAction: DontCare 0, Load 1, Clear 2.
    fn action(&self) -> usize {
        match self {
            Load::DontCare => 0,
            Load::Load => 1,
            Load::Clear(_) => 2,
        }
    }
}

pub struct ColorTarget<'a> {
    pub texture: &'a Texture,
    pub load: Load,
    pub layers: Layers,
}

/// The depth (and stencil, if the format has it) attachment of a pass.
pub struct DepthTarget<'a> {
    pub texture: &'a Texture,
    pub depth: Load<f64>,
    /// Ignored for formats without stencil.
    pub stencil: Load<u32>,
    pub layers: Layers,
}

/// The layers of an attachment a pass renders to: from depth plane `first` of a 3D
/// texture, or array slice `first` of an array texture; `count` > 1 makes the pass
/// layered (renderTargetArrayLength: the vertex function picks the layer with
/// `[[render_target_array_index]]`, relative to `first`; 0 without one).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layers {
    pub first: u32,
    pub count: u32,
}

impl Layers {
    /// Layer 0 only (2D textures and views of one slice).
    pub const SINGLE: Layers = Layers { first: 0, count: 1 };

    /// Whether `t` has these layers (depth planes of level 0 for 3D, slices otherwise).
    pub fn fit(&self, t: &Texture) -> bool {
        let have = if t.texture_type() == crate::TextureType::D3 {
            t.depth()
        } else {
            t.slices()
        };
        self.count > 0
            && self
                .first
                .checked_add(self.count)
                .is_some_and(|e| e <= have)
    }
}

/// Attachments of a render pass.
pub struct RenderPass<'a> {
    /// Color attachment i (None = no attachment at that index).
    pub colors: &'a [Option<ColorTarget<'a>>],
    pub depth: Option<DepthTarget<'a>>,
    /// A pass without any attachment (D3D11 UAV-only rendering): its raster size
    /// (renderTargetWidth/Height; one sample per pixel). Ignored when attachments exist.
    pub empty_size: Option<(u32, u32)>,
}

impl<'a> RenderPass<'a> {
    /// Color attachments only.
    pub fn colors(colors: &'a [Option<ColorTarget<'a>>]) -> Self {
        RenderPass {
            colors,
            depth: None,
            empty_size: None,
        }
    }
}

/// MTLClearColor (4 doubles: an HFA passed in d0-d3).
#[repr(C)]
struct ClearColor([f64; 4]);

/// MTLViewport.
#[repr(C)]
struct Viewport([f64; 6]);

/// MTLScissorRect.
#[repr(C)]
struct ScissorRect([usize; 4]);

/// A command queue. Create one per device and reuse it for every frame.
pub struct Queue(
    Id,
    std::sync::OnceLock<std::sync::Arc<crate::untracked::Engine>>,
    crate::TileLimits,
    /// Holds its commits instead of waiting on the GPU ([`crate::hold`]; None: borrowed via
    /// [`Queue::retain`]).
    Option<std::sync::Arc<crate::hold::Hold>>,
);
owned!(Queue);

impl Device {
    pub fn new_queue(&self) -> Result<Queue, String> {
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        // SAFETY: newCommandQueue returns a +1 MTLCommandQueue or nil.
        let q = unsafe { f(self.raw(), sel!("newCommandQueue")) };
        if q.is_null() {
            return Err("newCommandQueue failed".into());
        }
        let hold = crate::hold::Hold::start(self).inspect_err(|_| release(q))?;
        Ok(Queue(
            q,
            std::sync::OnceLock::new(),
            self.tile_limits(),
            Some(hold),
        ))
    }
}

impl Queue {
    /// Takes a new reference on a command queue made by someone else (MoltenVK's queue of a
    /// `VkQueue`: work committed here runs after what was committed there before). It holds no
    /// commits ([`crate::hold`]), since its other user's commits would overtake them: a wait
    /// encoded here blocks the caller instead (bounded).
    ///
    /// # Safety
    /// `raw` is nil (None) or a live `MTLCommandQueue`.
    pub unsafe fn retain(raw: Id) -> Option<Queue> {
        if raw.is_null() {
            return None;
        }
        // SAFETY: `raw` is a live `MTLCommandQueue` per caller contract.
        let limits = unsafe { Device::tile_limits_of_queue(raw) };
        Some(Queue(retain(raw), std::sync::OnceLock::new(), limits, None))
    }

    /// G1 GPU-UNTRACKED: orders the engine's resources ([crate::untracked]) in this queue's
    /// command buffers from now on (those made before stay as they are). Only for a queue whose
    /// command buffers one thread encodes and commits in a known order. False: Metal made no
    /// shared event (nothing changes).
    pub fn enable_untracked(&self) -> bool {
        if self.1.get().is_some() {
            return true;
        }
        match crate::untracked::Engine::new(self.0) {
            Some(e) => {
                let _ = self.1.set(std::sync::Arc::new(e));
                true
            }
            None => false,
        }
    }

    /// Whether [Queue::enable_untracked] took effect.
    pub fn untracked(&self) -> bool {
        self.1.get().is_some()
    }

    /// Waits until every command buffer committed so far reached Metal, for ordering against
    /// another queue (such as a Metal 4 queue). False when `limit` passed first. True at once on
    /// a borrowed queue ([`Queue::retain`]).
    pub fn settle(&self, limit: std::time::Duration) -> bool {
        self.3.as_ref().is_none_or(|h| h.settle(limit))
    }

    /// A new command buffer. It retains the resources its commands use, so they may be
    /// dropped by the caller before the GPU finishes.
    pub fn command_buffer(&self) -> CommandBuffer {
        let _pool = Pool::new();
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        // SAFETY: -[MTLCommandQueue commandBuffer] returns an autoreleased buffer; we take
        // our own reference before `_pool` drains.
        let cb = unsafe { f(self.0, sel!("commandBuffer")) };
        assert!(!cb.is_null(), "commandBuffer returned nil");
        let ut = self.1.get().cloned();
        CommandBuffer {
            raw: retain(cb),
            committed: false,
            render: None,
            blit: None,
            compute: None,
            samples: None,
            visibility: None,
            serial: ut.as_ref().map_or(0, |e| e.cb_new()),
            ut,
            tile_limits: self.2,
            held: self.3.clone().map(|hold| Held {
                hold,
                track: std::sync::Arc::default(),
                parts: Vec::new(),
                deps: Vec::new(),
                signals: Vec::new(),
            }),
            handed_over: Vec::new(),
            encoded: std::cell::Cell::new(false),
        }
    }
}

/// How long [`CommandBuffer::wait_signal`] waits for the final status after the signal, at least.
const SIGNAL_SLACK: std::time::Duration = std::time::Duration::from_millis(100);

/// One frame's (or one flush's) worth of GPU commands.
///
/// The command buffer owns the encoder it records into (at most one at a time, as Metal
/// requires): opening another encoder, committing or dropping ends the open one. Callers
/// reach the open encoder through [`CommandBuffer::render_encoder`]; nothing borrows the
/// command buffer between calls, so a long-lived owner (the executor) keeps both in one
/// struct without lifetime tricks.
pub struct CommandBuffer {
    pub(crate) raw: Id,
    pub(crate) committed: bool,
    pub(crate) render: Option<RenderEncoder>,
    pub(crate) blit: Option<crate::BlitEncoder>,
    pub(crate) compute: Option<crate::ComputeEncoder>,
    /// Stage-boundary samples of its encoders (`VMMATE_GPU_PASS_TIMES`, `counters`).
    pub(crate) samples: Option<Box<crate::counters::Samples>>,
    /// The visibility result buffer of the render passes begun from now on
    /// ([`CommandBuffer::set_visibility_buffer`]).
    visibility: Option<crate::Buffer>,
    /// G1: its queue's dependency engine (None: Metal tracks every hazard) and its serial there.
    pub(crate) ut: Option<std::sync::Arc<crate::untracked::Engine>>,
    pub(crate) serial: u64,
    tile_limits: crate::TileLimits,
    /// Its queue holds commits instead of waiting on the GPU ([`crate::hold`]).
    held: Option<Held>,
    /// Actions marking signals of the current Metal buffer as handed over once committed (or
    /// dropped).
    handed_over: Vec<vmmate_gpuwait::Action>,
    /// Something was encoded into `raw` that a later wait must not hold back.
    encoded: std::cell::Cell<bool>,
}

/// A command buffer's side of [`crate::hold`].
struct Held {
    hold: std::sync::Arc<crate::hold::Hold>,
    track: std::sync::Arc<crate::hold::Track>,
    /// What waits cut off the front, in order.
    parts: Vec<crate::hold::Part>,
    /// What `raw` waits for.
    deps: Vec<crate::hold::Dep>,
    /// CPU-side signals to run once `raw` and every earlier part on the queue have ended.
    signals: Vec<vmmate_gpuwait::Action>,
}

/// MTLVisibilityResultMode: what the draws of a render encoder count into the pass's
/// visibility result buffer ([`RenderEncoder::set_visibility_result_mode`]). Boolean works on
/// every GPU, Counting on Apple GPUs and Macs (every device this crate runs on).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisibilityMode {
    Disabled = 0,
    Boolean = 1,
    Counting = 2,
}

// SAFETY: a command buffer (with its encoder) may be handed to another thread (Metal
// allows encoding and committing from any one thread at a time); it is not Sync, since
// encoding takes `&mut self`.
unsafe impl Send for CommandBuffer {}

impl CommandBuffer {
    /// G1: the engine state of an encoder about to open (no encoder open); None when the
    /// queue tracks hazards itself.
    pub(crate) fn ut_open(
        &mut self,
        kind: crate::untracked::Kind,
    ) -> Option<Box<crate::untracked::Enc>> {
        let e = self.ut.clone()?;
        Some(e.open(self.serial, self.raw, kind))
    }

    /// The MTLCommandBuffer, for encoders this crate does not wrap. Under G1
    /// ([Queue::enable_untracked]) such an encoder sees no fence: put [CommandBuffer::barrier]
    /// before and after it.
    pub fn raw(&self) -> Id {
        self.encoded.set(true);
        self.raw
    }

    /// Whether its queue holds commits ([`crate::hold`]).
    pub(crate) fn is_held(&self) -> bool {
        self.held.is_some()
    }

    /// Marks that something was encoded outside an encoder of this crate.
    pub(crate) fn note_encoded(&self) {
        self.encoded.set(true);
    }

    /// Queues a CPU-side completion action for the current Metal buffer (held queues only).
    pub(crate) fn push_signal(&mut self, action: vmmate_gpuwait::Action) {
        if let Some(h) = &mut self.held {
            h.signals.push(action);
        }
    }

    /// Queues a hand-over action to run once the current Metal buffer is committed (or dropped).
    pub(crate) fn push_handed_over(&mut self, action: vmmate_gpuwait::Action) {
        self.handed_over.push(action);
    }

    pub(crate) fn track(&self) -> Option<&std::sync::Arc<crate::hold::Track>> {
        self.held.as_ref().map(|h| &h.track)
    }

    /// Everything encoded from here on is committed only once `dep` is there ([`crate::hold`]).
    /// Ends the open encoder. Only for a buffer that [`Self::is_held`].
    pub(crate) fn hold_until(&mut self, dep: crate::hold::Dep) {
        assert!(!self.committed, "encoding into a committed command buffer");
        self.end_encoding();
        if dep.event.signaled_value() >= dep.value {
            return;
        }
        if self.encoded.get() {
            self.cut();
        }
        if let Some(h) = &mut self.held {
            h.deps.push(dep);
        }
    }

    /// Goes on in a new Metal command buffer of the same queue; the one so far is committed before
    /// it, by [`Self::commit`].
    fn cut(&mut self) {
        self.finish_encoding();
        let next = {
            let _pool = Pool::new();
            let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
            // SAFETY: -[MTLCommandBuffer commandQueue] and -[MTLCommandQueue commandBuffer] on live
            // objects; the autoreleased buffer is retained before the pool drains.
            unsafe {
                let queue = get(self.raw, sel!("commandQueue"));
                retain(get(queue, sel!("commandBuffer")))
            }
        };
        assert!(!next.is_null(), "commandBuffer returned nil");
        let serial = self.ut.as_ref().map_or(0, |e| e.cb_after(self.serial));
        if let Some(h) = &mut self.held {
            h.parts.push(crate::hold::Part {
                raw: std::mem::replace(&mut self.raw, next),
                serial: std::mem::replace(&mut self.serial, serial),
                deps: std::mem::take(&mut h.deps),
                signals: std::mem::take(&mut h.signals),
                handed_over: std::mem::take(&mut self.handed_over),
            });
        }
        self.encoded.set(false);
    }

    /// The last encoding of a Metal command buffer: the open encoder, a pending rebased marker and
    /// the pass times.
    fn finish_encoding(&mut self) {
        self.end_encoding();
        if self
            .ut
            .as_ref()
            .is_some_and(|e| e.needs_rebase(self.serial))
        {
            self.seal_rebase_marker();
        }
        crate::counters::flush_stamps(self);
    }

    /// Whether its queue orders untracked resources ([Queue::enable_untracked]).
    pub fn untracked(&self) -> bool {
        self.ut.is_some()
    }

    /// States that this buffer is committed before `later` (same queue): encoders of
    /// `later` may then wait on its work (G1; without it, an uncommitted buffer counts as later
    /// in queue order and nothing waits on it).
    pub fn precedes(&self, later: &CommandBuffer) {
        if let Some(e) = &self.ut
            && later
                .ut
                .as_ref()
                .is_some_and(|l| std::sync::Arc::ptr_eq(e, l))
        {
            e.precedes(self.serial, later.serial);
        }
    }

    /// A full barrier (an event signal, then a wait for it) between the work encoded before and
    /// after it, for encoders the engine cannot see into. Ends the open encoder. Nothing when the
    /// queue tracks hazards itself.
    pub fn barrier(&mut self) {
        assert!(!self.committed, "encoding into a committed command buffer");
        if let Some(e) = self.ut.clone() {
            self.end_encoding();
            self.encoded.set(true);
            e.barrier(self.raw);
        }
    }

    /// An empty blit encoder that waits for the producers of `reads` and `writes` and records
    /// itself as their reader and writer: carries the engine's order across an opaque encoder.
    fn carrier(&mut self, reads: &[&Texture], writes: &[&Texture]) {
        let r: Vec<Id> = reads.iter().map(|t| t.raw()).collect();
        let w: Vec<Id> = writes.iter().map(|t| t.raw()).collect();
        if !r
            .iter()
            .chain(&w)
            .any(|&id| crate::untracked::is_ordered(id))
        {
            return;
        }
        let b = self.blit();
        if let Some(u) = b.1.as_mut() {
            u.blit_access(&r, &w);
            u.flush(b.0);
        }
        self.end_encoding();
    }

    /// Before an opaque encoder (MetalFX) reading `reads` and writing `writes`: waits for
    /// their producers, then a barrier.
    pub(crate) fn opaque_begin(&mut self, reads: &[&Texture], writes: &[&Texture]) {
        self.encoded.set(true);
        if self.ut.is_none() {
            return;
        }
        self.carrier(reads, writes);
        self.barrier();
    }

    /// After it: a barrier, then the textures' new reader and writer for later encoders.
    pub(crate) fn opaque_end(&mut self, reads: &[&Texture], writes: &[&Texture]) {
        if self.ut.is_none() {
            return;
        }
        self.barrier();
        self.carrier(reads, writes);
    }

    /// Render passes begun from now on carry `buffer` as their visibility result buffer (None:
    /// none), so their encoders can count samples into it
    /// ([`RenderEncoder::set_visibility_result_mode`]). Metal takes it on the pass descriptor
    /// only: a pass already open keeps what it began with.
    pub fn set_visibility_buffer(&mut self, buffer: Option<&crate::Buffer>) {
        self.visibility = buffer.cloned();
    }

    /// Whether render passes begun now carry a visibility result buffer.
    pub fn has_visibility_buffer(&self) -> bool {
        self.visibility.is_some()
    }

    /// Begin a render pass, ending the encoder that was open (if any). Returns the new
    /// encoder (also reachable later through [`CommandBuffer::render_encoder`] until it is
    /// ended). Every attachment is stored at the end of the pass.
    pub fn render_pass(&mut self, pass: &RenderPass<'_>) -> &mut RenderEncoder {
        self.try_render_pass(pass)
            .expect("renderCommandEncoderWithDescriptor returned nil")
    }

    /// Fallible [`CommandBuffer::render_pass`]: returns `Err` instead of panicking when
    /// Metal returns a `nil` encoder or `pass.colors.len() > MAX_COLOR_ATTACHMENTS`. Leaves
    /// no encoder open and does not corrupt counter slots or G1 untracked state on `Err`.
    pub fn try_render_pass(
        &mut self,
        pass: &RenderPass<'_>,
    ) -> Result<&mut RenderEncoder, crate::RenderPassError> {
        self.begin_render_pass(pass, false, &[])
    }

    /// [`CommandBuffer::render_pass`] whose store actions are decided later: every
    /// attachment starts as MTLStoreActionUnknown and is stored unless
    /// [`RenderEncoder::set_store`] says otherwise before the encoder ends (Metal requires
    /// the final action before `endEncoding`; the encoder sets it then). Lets the caller
    /// see what follows the pass (a discard, a clear of the attachment) before choosing.
    pub fn render_pass_deferred(&mut self, pass: &RenderPass<'_>) -> &mut RenderEncoder {
        self.try_render_pass_deferred(pass)
            .expect("renderCommandEncoderWithDescriptor returned nil")
    }

    /// Fallible [`CommandBuffer::render_pass_deferred`].
    pub fn try_render_pass_deferred(
        &mut self,
        pass: &RenderPass<'_>,
    ) -> Result<&mut RenderEncoder, crate::RenderPassError> {
        self.begin_render_pass(pass, true, &[])
    }

    /// [`CommandBuffer::render_pass_deferred`] whose multisampled colour attachments
    /// `resolves` (slot, single-sampled texture of the same format and size, level,
    /// slice) may also be resolved at the end of the pass, if
    /// [`RenderEncoder::set_resolve`] asks for it before the encoder ends (else the
    /// resolve texture is unused). Entries that do not fit Metal's rules are left out.
    pub fn render_pass_deferred_resolving(
        &mut self,
        pass: &RenderPass<'_>,
        resolves: &[(usize, &Texture, u32, u32)],
    ) -> &mut RenderEncoder {
        self.try_render_pass_deferred_resolving(pass, resolves)
            .expect("renderCommandEncoderWithDescriptor returned nil")
    }

    /// Fallible [`CommandBuffer::render_pass_deferred_resolving`].
    pub fn try_render_pass_deferred_resolving(
        &mut self,
        pass: &RenderPass<'_>,
        resolves: &[(usize, &Texture, u32, u32)],
    ) -> Result<&mut RenderEncoder, crate::RenderPassError> {
        self.begin_render_pass(pass, true, resolves)
    }

    fn begin_render_pass(
        &mut self,
        pass: &RenderPass<'_>,
        deferred: bool,
        resolves: &[(usize, &Texture, u32, u32)],
    ) -> Result<&mut RenderEncoder, crate::RenderPassError> {
        assert!(!self.committed, "encoding into a committed command buffer");
        self.end_encoding();
        if pass.colors.len() > crate::pipeline::MAX_COLOR_ATTACHMENTS {
            return Err(crate::RenderPassError::TooManyColorAttachments {
                count: pass.colors.len(),
                max: crate::pipeline::MAX_COLOR_ATTACHMENTS,
            });
        }
        let sampled = crate::counters::on()
            .then(|| {
                let info = crate::counters::PassInfo::new(
                    pass.colors
                        .iter()
                        .map(|c| c.as_ref().map(|c| c.texture))
                        .chain(pass.depth.as_ref().map(|d| Some(d.texture))),
                );
                crate::counters::slots(self, crate::counters::Kind::Render, Some(info))
            })
            .flatten();
        let mut ut = self.ut_open(crate::untracked::Kind::Render);
        let _pool = Pool::new();
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        let at = msg!(unsafe extern "C" fn(Id, Sel, usize) -> Id);
        let set_obj = msg!(unsafe extern "C" fn(Id, Sel, Id));
        let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
        let set_clear = msg!(unsafe extern "C" fn(Id, Sel, ClearColor));
        let set_f64 = msg!(unsafe extern "C" fn(Id, Sel, f64));
        let set_u32 = msg!(unsafe extern "C" fn(Id, Sel, u32));
        let encoder = msg!(unsafe extern "C" fn(Id, Sel, Id) -> Id);
        // MTLStoreActionStore, or MTLStoreActionUnknown (decided before endEncoding).
        const STORE: usize = 1;
        const UNKNOWN: usize = 4;
        let store = if deferred { UNKNOWN } else { STORE };
        let mut plan = Stores::default();
        let mut layered = 1;
        let mut place = |a: Id, t: &Texture, l: Layers| {
            assert!(l.fit(t), "attachment layers {l:?} outside the texture");
            layered = layered.max(l.count);
            let s = if t.texture_type() == crate::TextureType::D3 {
                sel!("setDepthPlane:")
            } else {
                sel!("setSlice:")
            };
            if l.first > 0 {
                // SAFETY: a live attachment descriptor; the plane / slice is inside the
                // texture (asserted above).
                unsafe { set(a, s, l.first as usize) };
            }
        };
        // SAFETY: the pass descriptor is autoreleased into `_pool`; attachment descriptors
        // are owned by it; textures are live for the call (the command buffer retains them);
        // the encoder is autoreleased and retained before `_pool` drains.
        let enc = unsafe {
            let desc = get(
                class!("MTLRenderPassDescriptor"),
                sel!("renderPassDescriptor"),
            );
            let atts = get(desc, sel!("colorAttachments"));
            for (i, c) in pass.colors.iter().enumerate() {
                let Some(c) = c else { continue };
                let a = at(atts, sel!("objectAtIndexedSubscript:"), i);
                c.texture.wake();
                set_obj(a, sel!("setTexture:"), c.texture.raw());
                place(a, c.texture, c.layers);
                if let Load::Clear(rgba) = c.load {
                    set_clear(a, sel!("setClearColor:"), ClearColor(rgba));
                }
                let ml = c.texture.memoryless();
                set(
                    a,
                    sel!("setLoadAction:"),
                    oracle_load(deferred, tile_load(ml, c.load.action())),
                );
                set(a, sel!("setStoreAction:"), tile_store(ml, deferred, store));
                if i < plan.colors.len() {
                    plan.colors[i] = Some(if ml { Store::DontCare } else { Store::Store });
                    plan.fixed[i] = ml;
                }
                if let Some(&(_, r, level, slice)) = resolves.iter().find(|x| x.0 == i)
                    && c.texture.samples() > 1
                    && r.samples() == 1
                    && r.format() == c.texture.format()
                    && level < r.levels()
                    && slice < r.slices()
                    && r.level_size(level) == (c.texture.width(), c.texture.height())
                    && c.layers.count == 1
                    && i < plan.resolvable.len()
                {
                    r.wake();
                    set_obj(a, sel!("setResolveTexture:"), r.raw());
                    set(a, sel!("setResolveLevel:"), level as usize);
                    set(a, sel!("setResolveSlice:"), slice as usize);
                    plan.resolvable[i] = true;
                }
            }
            if let Some(d) = &pass.depth {
                let a = get(desc, sel!("depthAttachment"));
                d.texture.wake();
                set_obj(a, sel!("setTexture:"), d.texture.raw());
                place(a, d.texture, d.layers);
                if let Load::Clear(z) = d.depth {
                    set_f64(a, sel!("setClearDepth:"), z);
                }
                let ml = d.texture.memoryless();
                let kept = if ml { Store::DontCare } else { Store::Store };
                set(
                    a,
                    sel!("setLoadAction:"),
                    oracle_load(deferred, tile_load(ml, d.depth.action())),
                );
                set(a, sel!("setStoreAction:"), tile_store(ml, deferred, store));
                plan.depth = Some(kept);
                plan.depth_fixed = ml;
                if d.texture.format().has_stencil() {
                    let a = get(desc, sel!("stencilAttachment"));
                    set_obj(a, sel!("setTexture:"), d.texture.raw());
                    place(a, d.texture, d.layers);
                    if let Load::Clear(s) = d.stencil {
                        set_u32(a, sel!("setClearStencil:"), s);
                    }
                    set(
                        a,
                        sel!("setLoadAction:"),
                        oracle_load(deferred, tile_load(ml, d.stencil.action())),
                    );
                    set(a, sel!("setStoreAction:"), tile_store(ml, deferred, store));
                    plan.stencil = Some(kept);
                }
            }
            if layered > 1 {
                set(desc, sel!("setRenderTargetArrayLength:"), layered as usize);
            }
            if let Some(v) = &self.visibility {
                set_obj(desc, sel!("setVisibilityResultBuffer:"), v.raw());
            }
            if let (Some((w, h)), true, None) = (
                pass.empty_size,
                pass.colors.iter().all(Option::is_none),
                &pass.depth,
            ) {
                set(desc, sel!("setRenderTargetWidth:"), w as usize);
                set(desc, sel!("setRenderTargetHeight:"), h as usize);
                set(desc, sel!("setDefaultRasterSampleCount:"), 1);
            }
            if let Some((buf, first, _)) = sampled {
                crate::counters::attach_render(desc, buf, first);
            }
            encoder(self.raw, sel!("renderCommandEncoderWithDescriptor:"), desc)
        };
        if enc.is_null() {
            if sampled.is_some()
                && let Some(s) = self.samples.as_mut()
            {
                s.unreserve();
            }
            let rebased = ut.as_ref().is_some_and(|u| u.is_rebased());
            drop(ut);
            if rebased {
                self.seal_rebase_marker();
            }
            let mut color_fmts = [None; crate::pipeline::MAX_COLOR_ATTACHMENTS];
            let mut samples = 1u32;
            for (dst, c) in color_fmts.iter_mut().zip(pass.colors.iter()) {
                if let Some(c) = c {
                    *dst = Some(c.texture.format());
                    samples = samples.max(c.texture.samples());
                }
            }
            let cost = self
                .tile_limits
                .pass_color_cost(&color_fmts[..pass.colors.len()], samples);
            return Err(crate::RenderPassError::NilEncoder { cost });
        }
        vmmate_bstats::unix::add(vmmate_bstats::col::ENC, 1);
        if crate::labels_on() {
            crate::set_label(enc, &pass_label(pass));
        }
        if let Some(u) = ut.as_mut() {
            // Declared once the encoder exists: a nil one must not replace the producers.
            let atts = pass.colors.iter().flatten().map(|c| c.texture);
            for t in atts
                .chain(resolves.iter().map(|r| r.1))
                .chain(pass.depth.as_ref().map(|d| d.texture))
            {
                u.access(t.raw(), true, crate::untracked::FRAG);
            }
            if let Some(v) = &self.visibility {
                u.access_slots(v.raw());
            }
            u.flush(enc);
        }
        Ok(self.render.insert(RenderEncoder {
            ut,
            raw: retain(enc),
            stores: deferred.then(|| Box::new(plan)),
            open: sampled.map(|s| Box::new(s.2)),
            visibility: self.visibility.is_some(),
            pipe_writes: crate::writes::ALL | crate::writes::RASTER,
            ds_writes: 0,
            written: 0,
            serial: {
                static ENCODERS: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(1);
                ENCODERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            },
        }))
    }

    /// Resolve (average) multisampled `src` into `dst_level`/`dst_slice` of the
    /// single-sampled `dst`: an empty render pass that loads `src` and stores it with
    /// MTLStoreActionMultisampleResolve. A depth format resolves its depth (and stencil)
    /// aspect from sample 0 (D3D9's RESZ, MTLMultisample{Depth,Stencil}ResolveFilterSample0).
    /// Ends the open encoder; leaves none open.
    pub fn resolve(
        &mut self,
        src: &Texture,
        dst: &Texture,
        (dst_level, dst_slice): (u32, u32),
    ) -> Result<(), String> {
        assert!(!self.committed, "encoding into a committed command buffer");
        src.wake();
        dst.wake();
        if src.samples() < 2 || dst.samples() != 1 || src.format() != dst.format() {
            return Err(format!(
                "resolve {:?} x{} -> {:?} x{}",
                src.format(),
                src.samples(),
                dst.format(),
                dst.samples()
            ));
        }
        if dst_level >= dst.levels() || dst_slice >= dst.slices() {
            return Err(format!(
                "resolve into level {dst_level} / slice {dst_slice}"
            ));
        }
        if dst.level_size(dst_level) != (src.width(), src.height()) {
            return Err("resolve between different sizes".into());
        }
        self.end_encoding();
        let sampled = crate::counters::on()
            .then(|| {
                let info = crate::counters::PassInfo::new(std::iter::once(Some(src)));
                crate::counters::slots(self, crate::counters::Kind::Render, Some(info))
            })
            .flatten();
        let mut ut = self.ut_open(crate::untracked::Kind::Render);
        let _pool = Pool::new();
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        let at = msg!(unsafe extern "C" fn(Id, Sel, usize) -> Id);
        let set_obj = msg!(unsafe extern "C" fn(Id, Sel, Id));
        let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
        let encoder = msg!(unsafe extern "C" fn(Id, Sel, Id) -> Id);
        let end = msg!(unsafe extern "C" fn(Id, Sel));
        // MTLLoadActionLoad, MTLStoreActionMultisampleResolve
        const LOAD: usize = 1;
        const RESOLVE: usize = 2;
        // SAFETY: as in `render_pass`; the resolve texture, level and slice were checked
        // against Metal's rules above (same format and size, single-sampled target). The
        // autoreleased encoder is ended before `_pool` drains.
        unsafe {
            let desc = get(
                class!("MTLRenderPassDescriptor"),
                sel!("renderPassDescriptor"),
            );
            // depth (and the stencil of the combined format) resolves sample 0: the
            // depth/stencil resolve filters' Sample0 (0), on every Apple-silicon GPU
            if src.format().has_stencil() {
                let s = get(desc, sel!("stencilAttachment"));
                set(s, sel!("setStencilResolveFilter:"), 0);
                set_obj(s, sel!("setTexture:"), src.raw());
                set(s, sel!("setLoadAction:"), LOAD);
                set(s, sel!("setStoreAction:"), RESOLVE);
                set_obj(s, sel!("setResolveTexture:"), dst.raw());
                set(s, sel!("setResolveLevel:"), dst_level as usize);
                set(s, sel!("setResolveSlice:"), dst_slice as usize);
            }
            let a = if src.format().is_depth() {
                let d = get(desc, sel!("depthAttachment"));
                set(d, sel!("setDepthResolveFilter:"), 0);
                d
            } else {
                at(
                    get(desc, sel!("colorAttachments")),
                    sel!("objectAtIndexedSubscript:"),
                    0,
                )
            };
            set_obj(a, sel!("setTexture:"), src.raw());
            set(a, sel!("setLoadAction:"), LOAD);
            set(a, sel!("setStoreAction:"), RESOLVE);
            set_obj(a, sel!("setResolveTexture:"), dst.raw());
            set(a, sel!("setResolveLevel:"), dst_level as usize);
            set(a, sel!("setResolveSlice:"), dst_slice as usize);
            if let Some((buf, first, _)) = sampled {
                crate::counters::attach_render(desc, buf, first);
            }
            let enc = encoder(self.raw, sel!("renderCommandEncoderWithDescriptor:"), desc);
            if enc.is_null() {
                if sampled.is_some()
                    && let Some(s) = self.samples.as_mut()
                {
                    s.unreserve();
                }
                let rebased = ut.as_ref().is_some_and(|u| u.is_rebased());
                drop(ut);
                if rebased {
                    self.seal_rebase_marker();
                }
                return Err("renderCommandEncoderWithDescriptor returned nil".into());
            }
            vmmate_bstats::unix::add(vmmate_bstats::col::ENC, 1);
            if let Some(u) = ut.as_mut() {
                // declared once the encoder exists: a nil one must not replace the producers
                u.access(src.raw(), false, crate::untracked::FRAG);
                u.access(dst.raw(), true, crate::untracked::FRAG);
                u.flush(enc);
                u.finish(enc);
            }
            end(enc, sel!("endEncoding"));
        }
        self.encoded.set(true);
        if let Some(s) = self.samples.as_mut() {
            s.ended();
        }
        Ok(())
    }

    /// The open render encoder (None once it was ended, or if none was opened).
    pub fn render_encoder(&mut self) -> Option<&mut RenderEncoder> {
        self.render.as_mut()
    }

    /// Whether a render pass is open.
    pub fn in_render_pass(&self) -> bool {
        self.render.is_some()
    }

    /// Whether a blit encoder is open.
    pub fn in_blit(&self) -> bool {
        self.blit.is_some()
    }

    /// End the open encoder, if any.
    pub fn end_encoding(&mut self) {
        if self.render.is_some() || self.blit.is_some() || self.compute.is_some() {
            self.encoded.set(true);
        }
        let open = match (&mut self.render, &mut self.compute) {
            (Some(r), _) => r.open.take(),
            (None, Some(c)) => c.1.take(),
            (None, None) => None,
        };
        self.render = None;
        self.blit = None;
        self.compute = None;
        if let Some(s) = self.samples.as_mut() {
            if let Some(o) = open {
                s.close(*o);
            }
            s.ended();
        }
    }

    pub fn is_committed(&self) -> bool {
        self.committed
    }

    /// GPU execution time of a completed command buffer (GPUEndTime - GPUStartTime), in
    /// seconds; 0 before completion.
    pub fn gpu_seconds(&self) -> f64 {
        if let Some(t) = self.track() {
            return t.gpu_seconds();
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> f64);
        // SAFETY: live command buffer; CFTimeInterval (double) getters, returned in a
        // register on arm64 and x86_64 (no fpret/stret variant needed for double).
        let (start, end) = unsafe {
            (
                f(self.raw, sel!("GPUStartTime")),
                f(self.raw, sel!("GPUEndTime")),
            )
        };
        if end > start { end - start } else { 0.0 }
    }

    /// GPUEndTime of a completed command buffer (host seconds, the `mach_absolute_time` clock
    /// of [`crate::displaylink::host_now_seconds`]); 0 before completion.
    pub fn gpu_end_time(&self) -> f64 {
        self.gpu_times().1
    }

    /// GPUStartTime and GPUEndTime of a completed command buffer (host seconds, the mach
    /// absolute clock); zeros before completion.
    pub fn gpu_times(&self) -> (f64, f64) {
        match self.track() {
            Some(t) => t.gpu_times(),
            None => crate::event::raw_gpu_times(self.raw),
        }
    }

    /// Immediately seals a pending rebased marker on this command buffer with a lightweight blit
    /// encoder whose fence update runs after this buffer's barrier, preserving cross-command-buffer
    /// ordering even if the failed render pass was this buffer's last user encoder.
    fn seal_rebase_marker(&mut self) {
        let Some(mut ut) = self.ut_open(crate::untracked::Kind::Blit) else {
            return;
        };
        let _pool = Pool::new();
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        // SAFETY: live uncommitted command buffer with no open encoder.
        let enc = unsafe { f(self.raw, sel!("blitCommandEncoder")) };
        if !enc.is_null() {
            ut.finish(enc);
            let end = msg!(unsafe extern "C" fn(Id, Sel));
            // SAFETY: live blit encoder opened above.
            unsafe { end(enc, sel!("endEncoding")) };
        }
    }

    /// End the open encoder and submit to the GPU (once; later calls do nothing).
    pub fn commit(&mut self) {
        if self.committed {
            return;
        }
        self.finish_encoding();
        self.committed = true;
        if let Some(h) = &mut self.held {
            // all of the queue's commits go through its hold, those that wait for nothing too
            let mut parts = std::mem::take(&mut h.parts);
            parts.push(crate::hold::Part {
                raw: retain(self.raw),
                serial: self.serial,
                deps: std::mem::take(&mut h.deps),
                signals: std::mem::take(&mut h.signals),
                handed_over: std::mem::take(&mut self.handed_over),
            });
            h.track.send(&h.hold, &mut parts, self.ut.as_ref());
            let last = parts.len() - 1;
            for (i, p) in parts.into_iter().enumerate() {
                if let Some(e) = self.ut.as_ref().filter(|_| i < last) {
                    e.commit(p.serial, p.raw);
                }
                release(p.raw);
            }
        } else {
            let f = msg!(unsafe extern "C" fn(Id, Sel));
            // SAFETY: -[MTLCommandBuffer commit] on a live buffer with no open encoder, exactly
            // once (a second commit is a Metal assertion failure).
            unsafe { f(self.raw, sel!("commit")) };
            for action in self.handed_over.drain(..) {
                action();
            }
        }
        if let Some(e) = &self.ut {
            e.commit(self.serial, self.raw);
        }
        vmmate_bstats::unix::add(vmmate_bstats::col::CB, 1);
        crate::counters::committed(self);
    }

    /// Block until the GPU finished the committed buffer; Err carries Metal's error.
    pub fn wait(&self) -> Result<(), String> {
        if !self.committed {
            // waitUntilCompleted on an uncommitted buffer never returns.
            return Err("wait on an uncommitted command buffer".into());
        }
        if let Some(t) = self.track() {
            return crate::event::wait_track(t);
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel));
        let t0 = vmmate_bstats::enabled().then(vmmate_bstats::unix::mono_ns);
        let tw = crate::timing::start();
        // SAFETY: waitUntilCompleted on a live, committed command buffer.
        unsafe { f(self.raw, sel!("waitUntilCompleted")) };
        crate::timing::waited(tw);
        if let Some(t0) = t0 {
            let ns = vmmate_bstats::unix::mono_ns().saturating_sub(t0);
            vmmate_bstats::unix::add(vmmate_bstats::col::FW_EXEC_NS, ns);
        }
        self.status()
    }

    /// [`Self::wait`] that gives up after `timeout` (None: still not complete; a GPU hang).
    /// An uncommitted buffer is an error at once (waiting for it could never end).
    pub fn wait_for(&self, timeout: std::time::Duration) -> Option<Result<(), String>> {
        if !self.committed {
            return Some(Err("wait on an uncommitted command buffer".into()));
        }
        crate::event::poll_until(timeout, || self.poll())
    }

    /// [`Self::wait_for`] through `event`, which this buffer signals with `value` as its last
    /// command ([`Self::encode_signal`], [`Self::finish_serial`]): a kernel wait on the event
    /// (`waitUntilSignaledValue`) instead of polling the status, so the caller wakes when the work
    /// ends rather than at its next nap (up to 1 ms late). Only the event ends the wait: this
    /// buffer's own status can be final while work before it still runs. On a held queue the signal
    /// also comes for failed and dropped work. After it the status is read until it is final (it
    /// follows at once). None: the event did not come within `timeout`.
    pub fn wait_signal(
        &self,
        event: &crate::SharedEvent,
        value: u64,
        timeout: std::time::Duration,
    ) -> Option<Result<(), String>> {
        if !self.committed {
            return Some(Err("wait on an uncommitted command buffer".into()));
        }
        let end = std::time::Instant::now() + timeout;
        if !event.wait(value, timeout) {
            return None;
        }
        let left = end.saturating_duration_since(std::time::Instant::now());
        self.wait_for(left.max(SIGNAL_SLACK))
    }

    /// Ok if the buffer completed, Err with Metal's error if it failed (or is pending).
    pub(crate) fn status(&self) -> Result<(), String> {
        if let Some(t) = self.track() {
            return t.status();
        }
        buffer_status(self.raw)
    }

    /// The buffer's status and Metal's error in one line ("completed" once it completed): what
    /// a wait that gave up reports.
    pub fn status_text(&self) -> String {
        self.status().err().unwrap_or_else(|| "completed".into())
    }
}

/// Ok if the live command buffer `raw` completed, Err with Metal's error if it failed
/// (or is pending).
pub(crate) fn buffer_status(raw: Id) -> Result<(), String> {
    let status = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
    let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
    // SAFETY: status / error on a live command buffer.
    unsafe {
        // MTLCommandBufferStatusCompleted = 4, Error = 5
        match status(raw, sel!("status")) {
            4 => Ok(()),
            s => {
                let _pool = Pool::new();
                let e = description(get(raw, sel!("error")));
                Err(format!("command buffer status {s}: {e}"))
            }
        }
    }
}

impl Drop for CommandBuffer {
    fn drop(&mut self) {
        // Metal requires every encoder to be ended before its command buffer is freed.
        self.end_encoding();
        if !self.committed
            && let Some(e) = &self.ut
        {
            e.drop_uncommitted(self.serial);
        }
        for p in self.held.iter_mut().flat_map(|h| h.parts.drain(..)) {
            if let Some(e) = &self.ut {
                e.drop_uncommitted(p.serial);
            }
            release(p.raw);
        }
        release(self.raw);
    }
}

/// What happens to an attachment's contents at the end of a pass whose store actions
/// were deferred ([`CommandBuffer::render_pass_deferred`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Store {
    /// Written back to the texture (MTLStoreActionStore).
    Store,
    /// Left undefined (MTLStoreActionDontCare): nothing is written to memory.
    DontCare,
    /// Stored when a draw of the encoder could have written it ([`RenderEncoder::writes`]),
    /// DontCare otherwise: for an attachment loaded from its texture, the texture keeps the
    /// contents it already had (Apple GPUs write nothing back for DontCare; the executor
    /// uses it only after its self-test proved that on this device).
    IfWritten,
}

impl Store {
    fn action(self) -> usize {
        match self {
            Store::DontCare => 0,
            Store::Store | Store::IfWritten => 1,
        }
    }

    /// The final store of an attachment whose bit in [`crate::writes`] is `bit`, given the
    /// encoder's written mask.
    fn resolve(self, bit: u16, written: u16) -> Store {
        match self {
            Store::IfWritten if written & bit == 0 => Store::DontCare,
            Store::IfWritten => Store::Store,
            s => s,
        }
    }
}

static KEPT_STORES: AtomicU64 = AtomicU64::new(0);
static KEPT_BYTES: AtomicU64 = AtomicU64::new(0);

/// [`Store::IfWritten`] attachments that ended DontCare (nothing wrote them) and their bytes
/// as given to [`RenderEncoder::set_store_if_written`], since the last call (process-wide).
pub fn take_kept() -> (u64, u64) {
    (
        KEPT_STORES.swap(0, Ordering::Relaxed),
        KEPT_BYTES.swap(0, Ordering::Relaxed),
    )
}

/// One attachment of a pass (for [`RenderEncoder::set_store`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attachment {
    Color(usize),
    Depth,
    Stencil,
}

/// A render encoder's label for GPU traces (`VMMATE_GPU_LABELS=1`): size, samples and
/// the attachments' formats with their load actions.
fn pass_label(pass: &RenderPass<'_>) -> String {
    let mut l = String::from("R");
    let first = pass.colors.iter().flatten().next().map(|c| c.texture);
    let first = first.or(pass.depth.as_ref().map(|d| d.texture));
    match (first, pass.empty_size) {
        (Some(t), _) => l.push_str(&format!(" {}x{} x{}", t.width(), t.height(), t.samples())),
        (None, Some((w, h))) => l.push_str(&format!(" {w}x{h} empty")),
        (None, None) => {}
    }
    for (i, c) in pass.colors.iter().enumerate() {
        if let Some(c) = c {
            l.push_str(&format!(
                " c{i}={:?}:{:?}",
                c.texture.format(),
                c.load.action()
            ));
        }
    }
    if let Some(d) = &pass.depth {
        l.push_str(&format!(
            " ds={:?}:{:?}",
            d.texture.format(),
            d.depth.action()
        ));
    }
    l
}

/// `VMMATE_TBDR_ORACLE` (a measurement, never a mode to play with: it corrupts every frame):
/// `loads` makes every Load of a deferred pass (the executor's game passes) DontCare, `stores`
/// every store of one, `both` both. The GPU time it removes bounds what any load/store
/// reduction can gain. Bit 1 loads, bit 2 stores.
fn oracle() -> u8 {
    static O: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *O.get_or_init(|| {
        let o = match std::env::var("VMMATE_TBDR_ORACLE")
            .ok()
            .as_deref()
            .map(str::trim)
        {
            Some("loads") => 1,
            Some("stores") => 2,
            Some("both") => 3,
            _ => 0,
        };
        if o != 0 {
            eprintln!(
                "vmmate-metal: VMMATE_TBDR_ORACLE={o}: pass loads/stores dropped (frames are wrong)"
            );
        }
        o
    })
}

/// A Load (1) of a deferred pass under the loads oracle is DontCare (0).
fn oracle_load(deferred: bool, action: usize) -> usize {
    if deferred && action == 1 && oracle() & 1 != 0 {
        0
    } else {
        action
    }
}

/// A memoryless attachment has nothing to load from: MTLLoadActionLoad (1) becomes
/// DontCare (0).
fn tile_load(memoryless: bool, action: usize) -> usize {
    if memoryless && action == 1 { 0 } else { action }
}

/// The store action an attachment's descriptor starts with: `store` (Store, or Unknown when
/// deferred), DontCare (0) for a memoryless attachment of a pass that is not deferred.
fn tile_store(memoryless: bool, deferred: bool, store: usize) -> usize {
    if memoryless && !deferred { 0 } else { store }
}

/// The final store actions of a deferred pass (None: no such attachment).
#[derive(Default)]
struct Stores {
    colors: [Option<Store>; 8],
    /// Colour attachment i is memoryless: its store stays DontCare (a resolve may be added).
    fixed: [bool; 8],
    /// The depth/stencil attachment is memoryless.
    depth_fixed: bool,
    /// A resolve texture is set on colour attachment i; `resolve[i]`: use it.
    resolvable: [bool; 8],
    resolve: [bool; 8],
    depth: Option<Store>,
    stencil: Option<Store>,
    /// Bytes of each [`Store::IfWritten`] attachment (colours 0-7, depth, stencil), for
    /// [`take_kept`].
    bytes: [u64; 10],
}

/// Records draws into one render pass. Owned by its [`CommandBuffer`], which ends it
/// (on `end_encoding`, the next encoder, `commit` or drop).
pub struct RenderEncoder {
    raw: Id,
    /// G1's view of the dependency engine (None: the queue tracks hazards itself).
    ut: Option<Box<crate::untracked::Enc>>,
    /// Deferred store actions, set on the encoder right before it ends.
    stores: Option<Box<Stores>>,
    /// Its sample slots' entry and shader tags (`VMMATE_GPU_PASS_TIMES`; None when off).
    open: Option<Box<crate::counters::Open>>,
    /// Its pass carries a visibility result buffer.
    visibility: bool,
    /// Process-wide number of this encoder ([`RenderEncoder::identity`]).
    serial: u64,
    /// What a draw with the current pipeline can write ([`RenderPipeline::writes`]; before
    /// any pipeline: everything).
    pipe_writes: u16,
    /// What the current depth/stencil state lets a rasterized draw write.
    ds_writes: u16,
    /// What the draws so far could have written ([`crate::writes`] bits).
    written: u16,
}

impl RenderEncoder {
    /// Names a shader pair (vertex, pixel bytecode hashes) this pass draws with, for
    /// `VMMATE_GPU_PASS_TIMES`'s attribution; nothing when sampling is off.
    pub fn tag(&mut self, vs: u64, ps: u64) {
        if let Some(o) = &mut self.open {
            o.tag((vs, ps));
        }
    }

    /// Whether this encoder's pass carries a visibility result buffer
    /// ([`CommandBuffer::set_visibility_buffer`]): only then may it count.
    pub fn has_visibility_buffer(&self) -> bool {
        self.visibility
    }

    /// A number naming this render encoder, never reused in the process.
    pub fn identity(&self) -> u64 {
        self.serial
    }

    /// Whether this encoder's store actions are deferred (see [`Self::set_store`]).
    pub fn store_deferred(&self) -> bool {
        self.stores.is_some()
    }

    /// Whether colour attachment `i` has a resolve texture (see
    /// [`CommandBuffer::render_pass_deferred_resolving`]).
    pub fn resolvable(&self, i: usize) -> bool {
        self.stores
            .as_ref()
            .is_some_and(|p| p.resolvable.get(i).copied().unwrap_or(false))
    }

    /// Resolves colour attachment `i` into its resolve texture when the pass ends (on top
    /// of its store action). Ignored without a resolve texture.
    pub fn set_resolve(&mut self, i: usize, on: bool) {
        if let Some(p) = self.stores.as_mut()
            && p.resolvable.get(i).copied().unwrap_or(false)
        {
            p.resolve[i] = on;
        }
    }

    /// Chooses the store action of attachment `a` of a deferred pass. Ignored when the
    /// pass was not deferred or has no such attachment (the attachment is then stored), and
    /// for memoryless attachments (never stored).
    pub fn set_store(&mut self, a: Attachment, s: Store) {
        let Some(p) = self.stores.as_mut() else {
            return;
        };
        let fixed = match a {
            Attachment::Color(i) => p.fixed.get(i).copied().unwrap_or(false),
            Attachment::Depth | Attachment::Stencil => p.depth_fixed,
        };
        if fixed {
            return;
        }
        let slot = match a {
            Attachment::Color(i) => p.colors.get_mut(i),
            Attachment::Depth => Some(&mut p.depth),
            Attachment::Stencil => Some(&mut p.stencil),
        };
        if let Some(Some(v)) = slot {
            *v = s;
        }
    }

    /// [`Self::set_store`] with [`Store::IfWritten`]; `bytes`: what its store moves (counted by
    /// [`take_kept`] when nothing wrote it).
    pub fn set_store_if_written(&mut self, a: Attachment, bytes: u64) {
        self.set_store(a, Store::IfWritten);
        if let Some(p) = self.stores.as_mut()
            && let Some(b) = attachment_bit(a)
        {
            p.bytes[b.trailing_zeros() as usize] = bytes;
        }
    }

    /// What the draws encoded so far could have written ([`crate::writes`] bits).
    pub fn writes(&self) -> u16 {
        self.written
    }

    /// G1: before a draw: the buffers it reads besides its binds (index, indirect arguments, at
    /// pre-raster), then the waits its accesses queued.
    fn ordered(&mut self, reads: &[Id]) {
        if let Some(u) = self.ut.as_mut() {
            for &r in reads {
                u.access(r, false, crate::untracked::PRE);
            }
            u.flush(self.raw);
        }
    }

    /// [`Self::ordered`] for a mesh draw (the encoder's fence update then covers object and mesh).
    fn ordered_mesh(&mut self, reads: &[Id]) {
        if let Some(u) = self.ut.as_mut() {
            u.drew_meshes();
        }
        self.ordered(reads);
    }

    /// A draw is encoded: what it can write joins [`Self::writes`].
    fn wrote(&mut self) {
        if self.pipe_writes & crate::writes::RASTER != 0 {
            self.written |= (self.pipe_writes & crate::writes::COLORS) | self.ds_writes;
        }
    }

    /// Whether a pipeline was set on this sampled encoder (it has GPU work, so Metal writes its samples).
    pub(crate) fn worked(&self) -> bool {
        self.open.as_ref().is_some_and(|o| o.worked())
    }

    pub fn set_pipeline(&mut self, p: &RenderPipeline) {
        if let Some(o) = &mut self.open {
            o.work();
        }
        self.pipe_writes = p.writes();
        if let Some(u) = &mut self.ut {
            u.set_stores(p.stage_stores());
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: live encoder and pipeline state.
        unsafe { f(self.raw, sel!("setRenderPipelineState:"), p.raw()) };
    }

    /// Bind `b` at `[[buffer(index)]]` of the vertex stage (vertex buffers 0..15,
    /// constant buffer n at 16 + n).
    pub fn set_vertex_buffer(&mut self, index: u32, b: &Buffer, offset: usize) {
        self.buffer(
            sel!("setVertexBuffer:offset:atIndex:"),
            VERTEX,
            index,
            b,
            offset,
        );
    }

    /// Bind a vertex buffer whose pipeline layout has [`crate::DYNAMIC_STRIDE`]:
    /// elements are `stride` bytes apart (a multiple of 4). Needs
    /// [`Device::supports_dynamic_strides`].
    pub fn set_vertex_buffer_with_stride(
        &mut self,
        index: u32,
        b: &Buffer,
        offset: usize,
        stride: u32,
    ) {
        if let Some(u) = &mut self.ut {
            u.bind(b.raw(), VERTEX, index);
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, usize, usize, usize));
        // SAFETY: live encoder and buffer; the caller checked the OS supports the selector.
        unsafe {
            f(
                self.raw,
                sel!("setVertexBuffer:offset:attributeStride:atIndex:"),
                b.raw(),
                offset,
                stride as usize,
                index as usize,
            )
        };
    }

    pub fn set_fragment_buffer(&mut self, index: u32, b: &Buffer, offset: usize) {
        self.buffer(
            sel!("setFragmentBuffer:offset:atIndex:"),
            FRAGMENT,
            index,
            b,
            offset,
        );
    }

    /// Small (< 4 KiB) constant data copied into the command stream (no buffer needed).
    pub fn set_vertex_bytes(&mut self, index: u32, data: &[u8]) {
        self.bytes(sel!("setVertexBytes:length:atIndex:"), index, data);
    }

    pub fn set_fragment_bytes(&mut self, index: u32, data: &[u8]) {
        self.bytes(sel!("setFragmentBytes:length:atIndex:"), index, data);
    }

    pub fn set_vertex_texture(&mut self, index: u32, t: &Texture) {
        self.texture(sel!("setVertexTexture:atIndex:"), VERTEX, index, t);
    }

    pub fn set_fragment_texture(&mut self, index: u32, t: &Texture) {
        self.texture(sel!("setFragmentTexture:atIndex:"), FRAGMENT, index, t);
    }

    /// `useResources:count:usage:stages:`: resources the encoder's shaders reach only
    /// through GPU addresses or resource IDs (descriptor heap records), so Metal tracks
    /// their hazards against earlier encoders and keeps them resident. `raw` holds live
    /// MTLResource ids ([`Texture::raw`], [`Buffer::raw`]); `write`: the shaders may write
    /// them (read | write usage); `stages`: MTLRenderStages bits (1 vertex, 2 fragment, 4
    /// tile, 8 object, 16 mesh).
    pub fn use_resources(&mut self, raw: &[Id], write: bool, stages: usize) {
        if raw.is_empty() {
            return;
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, *const Id, usize, usize, usize));
        // MTLResourceUsageRead = 1, Write = 2
        let usage = if write { 3 } else { 1 };
        if let Some(u) = &mut self.ut {
            let mut stage = 0;
            if stages & (1 | 8 | 16) != 0 {
                stage |= crate::untracked::PRE;
            }
            if stages & 2 != 0 || stage == 0 {
                stage |= crate::untracked::FRAG;
            }
            for &r in raw {
                u.access(r, write, stage);
            }
        }
        // SAFETY: live encoder; `raw` is an array of live MTLResource ids of `raw.len()`
        // elements, read during the call (the encoder retains what it uses).
        unsafe {
            f(
                self.raw,
                sel!("useResources:count:usage:stages:"),
                raw.as_ptr(),
                raw.len(),
                usage,
                stages,
            )
        };
    }

    pub fn set_depth_stencil_state(&mut self, s: &DepthStencilState) {
        self.ds_writes = s.writes();
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: live encoder and state.
        unsafe { f(self.raw, sel!("setDepthStencilState:"), s.raw()) };
    }

    pub fn set_cull_mode(&mut self, m: CullMode) {
        self.uint(sel!("setCullMode:"), m as usize);
    }

    pub fn set_front_facing_winding(&mut self, w: Winding) {
        self.uint(sel!("setFrontFacingWinding:"), w as usize);
    }

    pub fn set_triangle_fill_mode(&mut self, m: FillMode) {
        self.uint(sel!("setTriangleFillMode:"), m as usize);
    }

    pub fn set_depth_clip_mode(&mut self, m: DepthClip) {
        self.uint(sel!("setDepthClipMode:"), m as usize);
    }

    /// Depth bias: `bias` (constant, in units of the minimum resolvable depth step),
    /// `slope` (times the polygon's max depth slope), `clamp` (0 = unclamped).
    pub fn set_depth_bias(&mut self, bias: f32, slope: f32, clamp: f32) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, f32, f32, f32));
        // SAFETY: live encoder; three float arguments.
        unsafe {
            f(
                self.raw,
                sel!("setDepthBias:slopeScale:clamp:"),
                bias,
                slope,
                clamp,
            )
        };
    }

    fn uint(&mut self, s: Sel, v: usize) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, usize));
        // SAFETY: live encoder; an NSUInteger enum value from a Rust enum.
        unsafe { f(self.raw, s, v) };
    }

    /// Constant colour for the BlendColor factors (D3D11 OMSetBlendState's BlendFactor).
    pub fn set_blend_color(&mut self, [r, g, b, a]: [f32; 4]) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, f32, f32, f32, f32));
        // SAFETY: live encoder; four float arguments.
        unsafe {
            f(
                self.raw,
                sel!("setBlendColorRed:green:blue:alpha:"),
                r,
                g,
                b,
                a,
            )
        };
    }

    /// The following draws count into byte `offset` (a multiple of 8, inside the pass's
    /// visibility result buffer) with `mode`; Disabled stops counting. Metal resets the
    /// offsets an encoder uses when it begins, and writes them when the pass completes.
    pub fn set_visibility_result_mode(&mut self, mode: VisibilityMode, offset: usize) {
        assert!(
            offset.is_multiple_of(8),
            "visibility offset {offset} not 8-aligned"
        );
        let f = msg!(unsafe extern "C" fn(Id, Sel, usize, usize));
        // SAFETY: live encoder; NSUInteger mode and offset. The caller keeps the offset
        // inside the pass's visibility buffer (Metal validates it in debug layers).
        unsafe {
            f(
                self.raw,
                sel!("setVisibilityResultMode:offset:"),
                mode as usize,
                offset,
            )
        };
    }

    /// Stencil reference value for both faces (D3D11 OMSetDepthStencilState's StencilRef).
    pub fn set_stencil_reference(&mut self, value: u32) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, u32));
        // SAFETY: live encoder; uint32_t argument.
        unsafe { f(self.raw, sel!("setStencilReferenceValue:"), value) };
    }

    /// Bind `s` at `[[sampler(index)]]` of the vertex stage (index < 16).
    pub fn set_vertex_sampler(&mut self, index: u32, s: &Sampler) {
        self.sampler(sel!("setVertexSamplerState:atIndex:"), index, s);
    }

    pub fn set_fragment_sampler(&mut self, index: u32, s: &Sampler) {
        self.sampler(sel!("setFragmentSamplerState:atIndex:"), index, s);
    }

    /// D3D11_VIEWPORT: top-left x/y, width/height in pixels, depth range.
    pub fn set_viewport(&mut self, x: f32, y: f32, w: f32, h: f32, znear: f32, zfar: f32) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Viewport));
        let v = [x, y, w, h, znear, zfar].map(f64::from);
        // SAFETY: MTLViewport by value (6 doubles; passed indirectly per the arm64 ABI).
        unsafe { f(self.raw, sel!("setViewport:"), Viewport(v)) };
    }

    /// Scissor rectangle; must lie within the render target (Metal validation).
    pub fn set_scissor(&mut self, x: u32, y: u32, w: u32, h: u32) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, ScissorRect));
        let r = [x, y, w, h].map(|v| v as usize);
        // SAFETY: MTLScissorRect by value.
        unsafe { f(self.raw, sel!("setScissorRect:"), ScissorRect(r)) };
    }

    /// Viewports selected by `[[viewport_array_index]]` (D3D RSSetViewports with several;
    /// at most 16 on Apple GPUs, extra ones are dropped).
    pub fn set_viewports(&mut self, vs: &[[f32; 6]]) {
        let mut v = [const { Viewport([0.0; 6]) }; 16];
        let n = vs.len().min(16);
        for (d, s) in v.iter_mut().zip(vs) {
            *d = Viewport(s.map(f64::from));
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, *const Viewport, usize));
        // SAFETY: `n` MTLViewports, alive for the call.
        unsafe { f(self.raw, sel!("setViewports:count:"), v.as_ptr(), n) };
    }

    /// One scissor rectangle per viewport of [`Self::set_viewports`]; each must lie within
    /// the render target.
    pub fn set_scissors(&mut self, rs: &[(u32, u32, u32, u32)]) {
        let mut r = [const { ScissorRect([0; 4]) }; 16];
        let n = rs.len().min(16);
        for (d, &(x, y, w, h)) in r.iter_mut().zip(rs) {
            *d = ScissorRect([x, y, w, h].map(|v| v as usize));
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, *const ScissorRect, usize));
        // SAFETY: `n` MTLScissorRects, alive for the call.
        unsafe { f(self.raw, sel!("setScissorRects:count:"), r.as_ptr(), n) };
    }

    /// Whether this encoder takes a depth test range (`setDepthTestMinBound:maxBound:`).
    pub fn has_depth_test_bounds(&self) -> bool {
        crate::sampler::responds(self.raw, sel!("setDepthTestMinBound:maxBound:"))
    }

    /// D3D12 OMSetDepthBounds: fragments whose stored depth lies outside [min, max] are
    /// discarded (setDepthTestMinBound:maxBound:, macOS 26). Needs 0 <= min <= max <= 1.
    /// Returns false (and sets nothing) where the encoder lacks the selector.
    pub fn set_depth_test_bounds(&mut self, min: f32, max: f32) -> bool {
        let s = sel!("setDepthTestMinBound:maxBound:");
        if !self.has_depth_test_bounds() {
            return false;
        }
        if !(0.0..=1.0).contains(&min) || !(min..=1.0).contains(&max) {
            return false;
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, f32, f32));
        // SAFETY: live encoder that responds to the selector; range checked above.
        unsafe { f(self.raw, s, min, max) };
        true
    }

    /// DrawInstanced: `count` vertices from `start`, `instances` instances from
    /// `base_instance`.
    pub fn draw(
        &mut self,
        p: Primitive,
        start: u32,
        count: u32,
        instances: u32,
        base_instance: u32,
    ) {
        self.ordered(&[]);
        self.wrote();
        let f = msg!(unsafe extern "C" fn(Id, Sel, usize, usize, usize, usize, usize));
        // SAFETY: live encoder with a pipeline set (Metal validates the rest).
        unsafe {
            f(
                self.raw,
                sel!("drawPrimitives:vertexStart:vertexCount:instanceCount:baseInstance:"),
                p as usize,
                start as usize,
                count as usize,
                instances as usize,
                base_instance as usize,
            )
        };
    }

    /// DrawIndexedInstanced: `count` indices of type `ty` from `indices` at byte `offset`
    /// (a multiple of 4), each added to `base_vertex`.
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the Metal render encoder's indexed draw parameters"
    )]
    pub fn draw_indexed(
        &mut self,
        p: Primitive,
        count: u32,
        ty: IndexType,
        indices: &Buffer,
        offset: usize,
        instances: u32,
        base_vertex: i32,
        base_instance: u32,
    ) {
        self.ordered(&[indices.raw()]);
        self.wrote();
        let f = msg!(
            unsafe extern "C" fn(Id, Sel, usize, usize, usize, Id, usize, usize, isize, usize)
        );
        // SAFETY: live encoder and index buffer (retained by the command buffer).
        unsafe {
            f(
                self.raw,
                sel!(
                    "drawIndexedPrimitives:indexCount:indexType:indexBuffer:indexBufferOffset:instanceCount:baseVertex:baseInstance:"
                ),
                p as usize,
                count as usize,
                ty as usize,
                indices.raw(),
                offset,
                instances as usize,
                base_vertex as isize,
                base_instance as usize,
            )
        };
    }

    /// drawPrimitives with the vertex count, instance count, first vertex and base instance
    /// read on the GPU (MTLDrawPrimitivesIndirectArguments, 16 bytes at `args_offset` of
    /// `args`, a multiple of 4).
    pub fn draw_indirect(&mut self, p: Primitive, args: &Buffer, args_offset: usize) {
        self.ordered(&[args.raw()]);
        self.wrote();
        let f = msg!(unsafe extern "C" fn(Id, Sel, usize, Id, usize));
        // SAFETY: live encoder and argument buffer (retained by the command buffer).
        unsafe {
            f(
                self.raw,
                sel!("drawPrimitives:indirectBuffer:indirectBufferOffset:"),
                p as usize,
                args.raw(),
                args_offset,
            )
        };
    }

    /// drawIndexedPrimitives with the index count, instance count, first index, base
    /// vertex and base instance read on the GPU (MTLDrawIndexedPrimitivesIndirectArguments,
    /// 20 bytes at `args_offset` of `args`, a multiple of 4). Indices of type `ty` from
    /// `indices` at byte `offset`.
    pub fn draw_indexed_indirect(
        &mut self,
        p: Primitive,
        ty: IndexType,
        indices: &Buffer,
        offset: usize,
        args: &Buffer,
        args_offset: usize,
    ) {
        self.ordered(&[indices.raw(), args.raw()]);
        self.wrote();
        let f = msg!(unsafe extern "C" fn(Id, Sel, usize, usize, Id, usize, Id, usize));
        // SAFETY: live encoder, index and argument buffers (retained by the command buffer).
        unsafe {
            f(
                self.raw,
                sel!(
                    "drawIndexedPrimitives:indexType:indexBuffer:indexBufferOffset:indirectBuffer:indirectBufferOffset:"
                ),
                p as usize,
                ty as usize,
                indices.raw(),
                offset,
                args.raw(),
                args_offset,
            )
        };
    }

    // ---- tessellation (post-tessellation vertex functions)

    /// The per-patch factor buffer of the next `draw_patches` (instance stride 0).
    pub fn set_tessellation_factor_buffer(&mut self, b: &Buffer, offset: usize) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, usize, usize));
        // SAFETY: live encoder and buffer; Metal retains the buffer for the command buffer.
        unsafe {
            f(
                self.raw,
                sel!("setTessellationFactorBuffer:offset:instanceStride:"),
                b.raw(),
                offset,
                0,
            )
        };
        if let Some(u) = &mut self.ut {
            u.access(b.raw(), false, crate::untracked::PRE);
        }
    }

    /// `patches` patches from `start` with `control_points` each, one instance, no
    /// control point buffer (the vertex function reads its inputs from buffers).
    pub fn draw_patches(&mut self, control_points: u32, start: u32, patches: u32) {
        self.ordered(&[]);
        self.wrote();
        let f = msg!(unsafe extern "C" fn(Id, Sel, usize, usize, usize, Id, usize, usize, usize));
        // SAFETY: live encoder with a tessellation pipeline and a factor buffer set.
        unsafe {
            f(
                self.raw,
                sel!(
                    "drawPatches:patchStart:patchCount:patchIndexBuffer:patchIndexBufferOffset:instanceCount:baseInstance:"
                ),
                control_points as usize,
                start as usize,
                patches as usize,
                std::ptr::null_mut(),
                0,
                1,
                0,
            )
        };
    }

    // ---- mesh pipelines (geometry shader draws: the vertex shader as the object
    // function, the geometry shader as the mesh function; see vmmate-dxbc gs.rs)

    pub fn set_object_buffer(&mut self, index: u32, b: &Buffer, offset: usize) {
        self.buffer(
            sel!("setObjectBuffer:offset:atIndex:"),
            OBJECT,
            index,
            b,
            offset,
        );
    }

    pub fn set_mesh_buffer(&mut self, index: u32, b: &Buffer, offset: usize) {
        self.buffer(
            sel!("setMeshBuffer:offset:atIndex:"),
            MESH,
            index,
            b,
            offset,
        );
    }

    pub fn set_object_bytes(&mut self, index: u32, data: &[u8]) {
        self.bytes(sel!("setObjectBytes:length:atIndex:"), index, data);
    }

    pub fn set_mesh_bytes(&mut self, index: u32, data: &[u8]) {
        self.bytes(sel!("setMeshBytes:length:atIndex:"), index, data);
    }

    pub fn set_object_texture(&mut self, index: u32, t: &Texture) {
        self.texture(sel!("setObjectTexture:atIndex:"), OBJECT, index, t);
    }

    pub fn set_mesh_texture(&mut self, index: u32, t: &Texture) {
        self.texture(sel!("setMeshTexture:atIndex:"), MESH, index, t);
    }

    pub fn set_object_sampler(&mut self, index: u32, s: &Sampler) {
        self.sampler(sel!("setObjectSamplerState:atIndex:"), index, s);
    }

    pub fn set_mesh_sampler(&mut self, index: u32, s: &Sampler) {
        self.sampler(sel!("setMeshSamplerState:atIndex:"), index, s);
    }

    /// drawMeshThreadgroups: `groups` object threadgroups of `object_threads` threads;
    /// each launches the mesh threadgroups its object function asks for, of
    /// `mesh_threads` threads. Needs a mesh pipeline ([`Device::new_mesh_pipeline`]).
    pub fn draw_mesh_threadgroups(&mut self, groups: u32, object_threads: u32, mesh_threads: u32) {
        self.wrote();
        self.draw_mesh_threadgroups_3d(
            [groups, 1, 1],
            [object_threads, 1, 1],
            [mesh_threads, 1, 1],
        );
    }

    /// drawMeshThreadgroups with 3-D sizes: a `groups` grid of object threadgroups of
    /// `object_threads` threads (without an object function: of mesh threadgroups, and
    /// `object_threads` is ignored), mesh threadgroups of `mesh_threads` threads.
    pub fn draw_mesh_threadgroups_3d(
        &mut self,
        groups: [u32; 3],
        object_threads: [u32; 3],
        mesh_threads: [u32; 3],
    ) {
        self.ordered_mesh(&[]);
        self.wrote();
        let f = msg!(unsafe extern "C" fn(Id, Sel, MtlSize, MtlSize, MtlSize));
        // SAFETY: live encoder with a mesh pipeline set; MTLSize by value (24 bytes:
        // passed indirectly on arm64, in memory on x86_64, as Rust's C ABI does).
        unsafe {
            f(
                self.raw,
                sel!("drawMeshThreadgroups:threadsPerObjectThreadgroup:threadsPerMeshThreadgroup:"),
                MtlSize::of(groups),
                MtlSize::of(object_threads),
                MtlSize::of(mesh_threads),
            )
        };
    }

    /// drawMeshThreadgroupsWithIndirectBuffer: the grid read on the GPU from
    /// MTLDispatchThreadgroupsIndirectArguments (3 `u32`, the layout of
    /// D3D12_DISPATCH_MESH_ARGUMENTS) at `offset` (a multiple of 4) of `args`; thread
    /// counts as [`Self::draw_mesh_threadgroups_3d`].
    pub fn draw_mesh_threadgroups_indirect(
        &mut self,
        args: &Buffer,
        offset: usize,
        object_threads: [u32; 3],
        mesh_threads: [u32; 3],
    ) {
        self.ordered_mesh(&[args.raw()]);
        self.wrote();
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, usize, MtlSize, MtlSize));
        // SAFETY: live encoder with a mesh pipeline set and a live argument buffer (the
        // command buffer retains it); MTLSize by value as above.
        unsafe {
            f(
                self.raw,
                sel!(
                    "drawMeshThreadgroupsWithIndirectBuffer:indirectBufferOffset:threadsPerObjectThreadgroup:threadsPerMeshThreadgroup:"
                ),
                args.raw(),
                offset,
                MtlSize::of(object_threads),
                MtlSize::of(mesh_threads),
            )
        };
    }

    fn buffer(&mut self, s: Sel, stage: u8, index: u32, b: &Buffer, offset: usize) {
        if let Some(u) = &mut self.ut {
            u.bind(b.raw(), stage, index);
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, usize, usize));
        // SAFETY: live encoder and buffer.
        unsafe { f(self.raw, s, b.raw(), offset, index as usize) };
    }

    fn bytes(&mut self, s: Sel, index: u32, data: &[u8]) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, *const c_void, usize, usize));
        // SAFETY: Metal copies `data` into the command stream during the call.
        unsafe {
            f(
                self.raw,
                s,
                data.as_ptr().cast(),
                data.len(),
                index as usize,
            )
        };
    }

    fn texture(&mut self, s: Sel, stage: u8, index: u32, t: &Texture) {
        if let Some(u) = &mut self.ut {
            u.bind(t.raw(), stage, TEXTURE_SLOT | index);
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, usize));
        // SAFETY: live encoder and texture.
        unsafe { f(self.raw, s, t.raw(), index as usize) };
    }

    fn sampler(&mut self, s: Sel, index: u32, sampler: &Sampler) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, usize));
        // SAFETY: live encoder and sampler state (the encoder retains it).
        unsafe { f(self.raw, s, sampler.raw(), index as usize) };
    }
}

use crate::untracked::stores::{FRAGMENT, MESH, OBJECT, VERTEX};

/// The slot ids of texture binds in [`crate::untracked::Enc::bind`] (buffers use the index).
const TEXTURE_SLOT: u32 = 1 << 16;

/// An attachment's [`crate::writes`] bit (None: a colour slot past 7).
fn attachment_bit(a: Attachment) -> Option<u16> {
    match a {
        Attachment::Color(i) if i < 8 => Some(1 << i),
        Attachment::Color(_) => None,
        Attachment::Depth => Some(crate::writes::DEPTH),
        Attachment::Stencil => Some(crate::writes::STENCIL),
    }
}

impl Drop for RenderEncoder {
    fn drop(&mut self) {
        if let Some(mut p) = self.stores.take() {
            let w = self.written;
            let (mut kept, mut bytes) = (0u64, 0u64);
            let sizes = p.bytes;
            let mut fin = |s: &mut Option<Store>, bit: u16| {
                if let Some(v) = s {
                    let r = v.resolve(bit, w);
                    if *v == Store::IfWritten && r == Store::DontCare {
                        kept += 1;
                        bytes += sizes[bit.trailing_zeros() as usize];
                    }
                    *v = r;
                }
            };
            for i in 0..8 {
                fin(&mut p.colors[i], 1 << i);
            }
            fin(&mut p.depth, crate::writes::DEPTH);
            fin(&mut p.stencil, crate::writes::STENCIL);
            if oracle() & 2 != 0 {
                for v in p
                    .colors
                    .iter_mut()
                    .chain([&mut p.depth, &mut p.stencil])
                    .flatten()
                {
                    *v = Store::DontCare;
                }
            }
            if kept > 0 {
                KEPT_STORES.fetch_add(kept, Ordering::Relaxed);
                KEPT_BYTES.fetch_add(bytes, Ordering::Relaxed);
            }
            let at = msg!(unsafe extern "C" fn(Id, Sel, usize, usize));
            let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
            // SAFETY: a live encoder whose descriptor had MTLStoreActionUnknown on exactly
            // these attachments; Metal requires the final action before endEncoding.
            unsafe {
                for (i, c) in p.colors.iter().enumerate() {
                    if let Some(c) = c {
                        // MTLStoreActionMultisampleResolve 2, StoreAndMultisampleResolve 3
                        let a = match (c, p.resolve[i]) {
                            (Store::DontCare, true) => 2,
                            (Store::Store | Store::IfWritten, true) => 3,
                            (c, false) => c.action(),
                        };
                        at(self.raw, sel!("setColorStoreAction:atIndex:"), a, i);
                    }
                }
                if let Some(d) = p.depth {
                    set(self.raw, sel!("setDepthStoreAction:"), d.action());
                }
                if let Some(st) = p.stencil {
                    set(self.raw, sel!("setStencilStoreAction:"), st.action());
                }
            }
        }
        if let Some(mut u) = self.ut.take() {
            u.finish(self.raw);
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel));
        // SAFETY: every pass is ended exactly once, then our reference released.
        unsafe { f(self.raw, sel!("endEncoding")) };
        release(self.raw);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PipelineDesc, PixelFormat, StorageMode, TextureUsage};
    use crate::{VertexAttribute, VertexFormat, VertexLayout};

    const MSL: &str = "#include <metal_stdlib>
using namespace metal;
struct In { float2 pos [[attribute(0)]]; };
vertex float4 vs_main(In in [[stage_in]]) { return float4(in.pos, 0, 1); }
fragment float4 ps_main(constant float4 *cb0 [[buffer(16)]]) { return cb0[0]; }
";

    fn floats(v: &[f32]) -> Vec<u8> {
        v.iter().flat_map(|f| f.to_le_bytes()).collect()
    }

    fn pixel(t: &Texture, x: u32, y: u32) -> [u8; 4] {
        let mut p = [0u8; 4];
        t.read((x, y, 1, 1), &mut p, 4).unwrap();
        p
    }

    #[test]
    fn triangle_draw_has_exact_center_and_clear_colors() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let queue = dev.new_queue().unwrap();
        let lib = dev.compile(MSL).unwrap();
        let (vs, ps) = (
            lib.function("vs_main").unwrap(),
            lib.function("ps_main").unwrap(),
        );
        for fmt in [PixelFormat::Rgba8Unorm, PixelFormat::Bgra8Unorm] {
            let pipe = dev
                .new_render_pipeline(&PipelineDesc {
                    vertex: &vs,
                    fragment: Some(&ps),
                    colors: &[Some(fmt)],
                    depth: None,
                    blend: &[],
                    alpha_to_coverage: false,
                    samples: 1,
                    input_primitive: None,
                    attributes: &[VertexAttribute {
                        location: 0,
                        format: VertexFormat::FLOAT2,
                        buffer: 0,
                        offset: 0,
                    }],
                    layouts: &[VertexLayout {
                        buffer: 0,
                        stride: 8,
                        instance_step_rate: 0,
                    }],
                })
                .unwrap();
            let target = dev
                .new_texture_2d(fmt, 8, 8, TextureUsage::RENDER_TARGET, StorageMode::Shared)
                .unwrap();
            let verts = dev
                .new_buffer_with_bytes(&floats(&[-0.5, -0.5, 0.5, -0.5, 0.0, 0.5]))
                .unwrap();
            let color = dev
                .new_buffer_with_bytes(&floats(&[0.2, 0.6, 1.0, 1.0]))
                .unwrap();

            let mut cb = queue.command_buffer();
            let enc = cb.render_pass(&RenderPass::colors(&[Some(ColorTarget {
                texture: &target,
                load: Load::Clear([0.0, 0.0, 1.0, 1.0]),
                layers: Layers::SINGLE,
            })]));
            enc.set_pipeline(&pipe);
            enc.set_vertex_buffer(0, &verts, 0);
            enc.set_fragment_buffer(16, &color, 0);
            enc.draw(Primitive::Triangle, 0, 3, 1, 0);
            assert!(cb.in_render_pass());
            assert!(cb.wait().is_err(), "uncommitted buffers are not waited on");
            cb.commit(); // ends the open pass
            assert!(!cb.in_render_pass() && cb.render_encoder().is_none());
            cb.commit();
            cb.wait().unwrap();

            let (inside, clear) = match fmt {
                PixelFormat::Bgra8Unorm => ([255, 153, 51, 255], [255, 0, 0, 255]),
                _ => ([51, 153, 255, 255], [0, 0, 255, 255]),
            };
            assert_eq!(pixel(&target, 4, 4), inside, "{fmt:?} center");
            assert_eq!(pixel(&target, 0, 0), clear, "{fmt:?} corner");
            assert_eq!(pixel(&target, 7, 7), clear, "{fmt:?} corner");
        }
    }

    #[test]
    fn indexed_instanced_draw_with_inline_constants_and_load_action() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let queue = dev.new_queue().unwrap();
        let lib = dev.compile(MSL).unwrap();
        let (vs, ps) = (
            lib.function("vs_main").unwrap(),
            lib.function("ps_main").unwrap(),
        );
        let fmt = PixelFormat::Rgba8Unorm;
        let pipe = dev
            .new_render_pipeline(&PipelineDesc {
                vertex: &vs,
                fragment: Some(&ps),
                colors: &[Some(fmt)],
                depth: None,
                blend: &[],
                alpha_to_coverage: false,
                samples: 1,
                input_primitive: None,
                attributes: &[VertexAttribute {
                    location: 0,
                    format: VertexFormat::FLOAT2,
                    buffer: 1,
                    offset: 8,
                }],
                layouts: &[VertexLayout {
                    buffer: 1,
                    stride: 16,
                    instance_step_rate: 0,
                }],
            })
            .unwrap();
        let target = dev
            .new_texture_2d(fmt, 8, 8, TextureUsage::RENDER_TARGET, StorageMode::Shared)
            .unwrap();
        target.upload((0, 0, 8, 8), &[7u8; 256], 32).unwrap();
        // two leading junk vertices (skipped by base_vertex), interleaved junk floats
        // before each position (attribute offset 8): a quad covering the left half
        #[rustfmt::skip]
        let verts = floats(&[
            9.0, 9.0, 9.0, 9.0,   9.0, 9.0, 9.0, 9.0,
            9.0, 9.0, -1.0, -1.0, 9.0, 9.0, 0.0, -1.0,
            9.0, 9.0, 0.0, 1.0,   9.0, 9.0, -1.0, 1.0,
        ]);
        let verts = dev.new_buffer_with_bytes(&verts).unwrap();
        let idx: Vec<u8> = [0u16, 1, 2, 0, 2, 3]
            .iter()
            .flat_map(|i| i.to_le_bytes())
            .collect();
        let idx = dev.new_buffer_with_bytes(&idx).unwrap();

        let mut cb = queue.command_buffer();
        let enc = cb.render_pass(&RenderPass::colors(&[Some(ColorTarget {
            texture: &target,
            load: Load::Load,
            layers: Layers::SINGLE,
        })]));
        enc.set_pipeline(&pipe);
        enc.set_vertex_buffer(1, &verts, 0);
        enc.set_fragment_bytes(16, &floats(&[1.0, 0.2, 0.0, 1.0]));
        enc.draw_indexed(Primitive::Triangle, 6, IndexType::U16, &idx, 0, 1, 2, 0);
        cb.end_encoding();
        assert!(cb.render_encoder().is_none());
        cb.commit();
        cb.wait().unwrap();

        assert_eq!(pixel(&target, 1, 4), [255, 51, 0, 255], "drawn left half");
        assert_eq!(pixel(&target, 6, 4), [7, 7, 7, 7], "loaded right half kept");
    }

    /// One pipeline with a dynamic-stride layout draws buffers of two different strides.
    #[test]
    fn dynamic_strides_come_with_the_binding() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        assert!(dev.supports_dynamic_strides(), "macOS 14+");
        let queue = dev.new_queue().unwrap();
        let lib = dev.compile(MSL).unwrap();
        let (vs, ps) = (
            lib.function("vs_main").unwrap(),
            lib.function("ps_main").unwrap(),
        );
        let fmt = PixelFormat::Rgba8Unorm;
        let pipe = dev
            .new_render_pipeline(&PipelineDesc {
                vertex: &vs,
                fragment: Some(&ps),
                colors: &[Some(fmt)],
                depth: None,
                blend: &[],
                alpha_to_coverage: false,
                samples: 1,
                input_primitive: None,
                attributes: &[VertexAttribute {
                    location: 0,
                    format: VertexFormat::FLOAT2,
                    buffer: 0,
                    offset: 0,
                }],
                layouts: &[VertexLayout {
                    buffer: 0,
                    stride: crate::DYNAMIC_STRIDE,
                    instance_step_rate: 0,
                }],
            })
            .unwrap();
        let target = dev
            .new_texture_2d(fmt, 8, 8, TextureUsage::RENDER_TARGET, StorageMode::Shared)
            .unwrap();
        // left-half quad, tightly packed (stride 8)
        #[rustfmt::skip]
        let tight = floats(&[-1.0, -1.0, 0.0, -1.0, 0.0, 1.0,  -1.0, -1.0, 0.0, 1.0, -1.0, 1.0]);
        // right-half quad with 8 junk bytes after each position (stride 16)
        #[rustfmt::skip]
        let padded = floats(&[
            0.0, -1.0, 9.0, 9.0,  1.0, -1.0, 9.0, 9.0,  1.0, 1.0, 9.0, 9.0,
            0.0, -1.0, 9.0, 9.0,  1.0, 1.0, 9.0, 9.0,   0.0, 1.0, 9.0, 9.0,
        ]);
        let (tight, padded) = (
            dev.new_buffer_with_bytes(&tight).unwrap(),
            dev.new_buffer_with_bytes(&padded).unwrap(),
        );
        let mut cb = queue.command_buffer();
        let e = cb.render_pass(&RenderPass::colors(&[Some(ColorTarget {
            texture: &target,
            load: Load::Clear([0.0; 4]),
            layers: Layers::SINGLE,
        })]));
        e.set_pipeline(&pipe);
        e.set_vertex_buffer_with_stride(0, &tight, 0, 8);
        e.set_fragment_bytes(16, &floats(&[1.0, 0.0, 0.0, 1.0]));
        e.draw(Primitive::Triangle, 0, 6, 1, 0);
        e.set_vertex_buffer_with_stride(0, &padded, 0, 16);
        e.set_fragment_bytes(16, &floats(&[0.0, 1.0, 0.0, 1.0]));
        e.draw(Primitive::Triangle, 0, 6, 1, 0);
        cb.commit();
        cb.wait().unwrap();
        assert_eq!(pixel(&target, 1, 4), [255, 0, 0, 255], "stride 8");
        assert_eq!(pixel(&target, 6, 4), [0, 255, 0, 255], "stride 16");
    }

    /// A pass with no attachment 0 renders into attachment 1, a 2D view of mip 1 of an
    /// array texture's slice 1; nothing else changes.
    #[test]
    fn render_into_a_mip_view_through_a_pass_with_a_hole() {
        vmmate_gpulock::gpu_test_guard!();
        use crate::{TextureDesc, TextureType};
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let queue = dev.new_queue().unwrap();
        let lib = dev
            .compile(
                "#include <metal_stdlib>
using namespace metal;
struct Out { float4 c1 [[color(1)]]; };
vertex float4 vs_main(uint vid [[vertex_id]]) {
    float2 p = float2((vid << 1) & 2, vid & 2);
    return float4(p * 2 - 1, 0, 1);
}
fragment Out ps_main() { Out o; o.c1 = float4(0.2, 0.4, 0.6, 1.0); return o; }
",
            )
            .unwrap();
        let (vs, ps) = (
            lib.function("vs_main").unwrap(),
            lib.function("ps_main").unwrap(),
        );
        let fmt = PixelFormat::Rgba8Unorm;
        let pipe = dev
            .new_render_pipeline(&PipelineDesc {
                vertex: &vs,
                fragment: Some(&ps),
                colors: &[None, Some(fmt)],
                depth: None,
                blend: &[],
                alpha_to_coverage: false,
                samples: 1,
                input_primitive: None,
                attributes: &[],
                layouts: &[],
            })
            .unwrap();
        let tex = dev
            .new_texture(&TextureDesc {
                ty: TextureType::D2Array,
                format: fmt,
                width: 8,
                height: 8,
                depth: 1,
                levels: 2,
                slices: 2,
                samples: 1,
                usage: TextureUsage::RENDER_TARGET | TextureUsage::SHADER_READ,
                storage: StorageMode::Shared,
                cpu_optimized: false,
            })
            .unwrap();
        let view = tex.view(fmt, TextureType::D2, 1..2, 1..2).unwrap();
        let mut cb = queue.command_buffer();
        let e = cb.render_pass(&RenderPass::colors(&[
            None,
            Some(ColorTarget {
                texture: &view,
                load: Load::Clear([0.0; 4]),
                layers: Layers::SINGLE,
            }),
        ]));
        e.set_pipeline(&pipe);
        e.draw(Primitive::Triangle, 0, 3, 1, 0);
        cb.commit();
        cb.wait().unwrap();
        let drawn: Vec<u8> = [51u8, 102, 153, 255].repeat(16);
        assert_eq!(tex.read_level(1, 1).unwrap(), drawn);
        assert_eq!(tex.read_level(1, 0).unwrap(), vec![0; 64], "other slice");
        assert_eq!(tex.read_level(0, 1).unwrap(), vec![0; 256], "other level");
    }

    /// Opening a pass ends the previous one; a command buffer dropped with a pass open
    /// (never committed) ends it first (the debug layer asserts otherwise).
    #[test]
    fn encoders_are_owned_by_the_command_buffer() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let queue = dev.new_queue().unwrap();
        let fmt = PixelFormat::Rgba8Unorm;
        let usage = TextureUsage::RENDER_TARGET;
        let a = dev
            .new_texture_2d(fmt, 4, 4, usage, StorageMode::Shared)
            .unwrap();
        let b = dev
            .new_texture_2d(fmt, 4, 4, usage, StorageMode::Shared)
            .unwrap();
        let mut cb = queue.command_buffer();
        cb.render_pass(&RenderPass::colors(&[Some(ColorTarget {
            texture: &a,
            load: Load::Clear([1.0, 0.0, 0.0, 1.0]),
            layers: Layers::SINGLE,
        })]));
        // ends a's pass, then clears b
        cb.render_pass(&RenderPass::colors(&[Some(ColorTarget {
            texture: &b,
            load: Load::Clear([0.0, 1.0, 0.0, 1.0]),
            layers: Layers::SINGLE,
        })]));
        assert!(cb.render_encoder().is_some());
        cb.commit();
        cb.wait().unwrap();
        assert_eq!(pixel(&a, 2, 2), [255, 0, 0, 255]);
        assert_eq!(pixel(&b, 2, 2), [0, 255, 0, 255]);

        let mut dropped = queue.command_buffer();
        dropped.render_pass(&RenderPass::colors(&[Some(ColorTarget {
            texture: &a,
            load: Load::Load,
            layers: Layers::SINGLE,
        })]));
        drop(dropped);
    }
}
