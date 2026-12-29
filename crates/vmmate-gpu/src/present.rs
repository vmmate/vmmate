//! Zero-copy, asynchronous Present: the GPU copies the presented texture straight into
//! memory the sink owns (a window frame's shared file mapping, wrapped in a no-copy Metal
//! buffer), and a presenter thread publishes it when the GPU is done. The app thread
//! never waits for the GPU and the CPU never touches the pixels.
//!
//! Readers of the destination must never see a half-written image, so the copy is gated:
//! the command buffer signals `reached` once everything before the copy has executed,
//! then waits for `go`. The presenter thread waits for `reached`, takes the destination's
//! write lock ([`Publish::begin`]: the frame's seqlock), signals `go`, waits for the copy
//! to complete and releases the lock ([`Publish::end`]). The lock is held for the copy
//! only, never for the app's rendering before it (a GPU-bound app would otherwise keep
//! its frame locked most of the time). The GPU idles for one CPU wake-up per Present,
//! unless the frame copy queue is on ([`FrameCopies`], `VMMATE_FRAME_COPY_QUEUE=1`): the
//! render queue then only snapshots the image and the gated copy waits on a queue of its own.
//! RGBA textures are copied as they are, then a compute pass swaps red and blue in place
//! (inside the same locked window), since a blit cannot reorder channels.
//!
//! Presents queue in order; at most [`MAX_QUEUED`] are outstanding (the next Present
//! waits for the oldest, like DXGI's maximum frame latency), so an app presenting faster
//! than the GPU copies is throttled instead of queueing without bound. With
//! `VMMATE_FRAME_LATENCY` (LQ1, [`vmmate_gpucmd::latency`]) the depth is the policy's: 2 or 3.

use std::any::Any;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use vmmate_gpucmd::copyq;
use vmmate_metal::{Buffer, Completion, ComputePipeline, SharedEvent};
use vmmate_upscale::profile::PresentFilter;

/// The executor's window layer copies on a queue of their own ([`LayerCopies::copy_buffer`]):
/// each waits (held on the CPU, bounded by [`GATE_TIMEOUT_S`]) for the frame's batch (the
/// executor's event) and signals `done` with its number; the executor's next command buffer waits
/// for the last one (it may write the texture being copied).
#[derive(Default)]
pub(crate) struct LayerCopies {
    queue: Option<vmmate_metal::Queue>,
    done: Option<SharedEvent>,
    /// Copies committed / waited for by an executor command buffer, per queue (async compute
    /// lanes: a buffer of one queue waiting orders nothing on the other).
    count: u64,
    waited: [u64; vmmate_gpucmd::asyncq::LANES],
    /// Reserved textures' mappings (`tiled`): every buffer that waits for the copies waits
    /// for them too.
    pub(crate) tiles: crate::tiled::Gate,
    /// The last native-list group (`d12n::glue`): every buffer that waits for the
    /// copies waits for it too.
    pub(crate) d12n: crate::d12n::glue::ClassicGate,
    /// Zero-copy presents ([`ZeroCopy`]): a feed's draw of an image the app writes again,
    /// which executor buffers wait for (event, draw, waited per queue), one entry per feed.
    draws: Vec<(SharedEvent, u64, [u64; vmmate_gpucmd::asyncq::LANES])>,
}

impl LayerCopies {
    /// A command buffer on the copy queue that starts once `event` reached `after`; None
    /// if the copy queue is disabled or the queue or event cannot be made (the caller copies
    /// in its own buffer).
    pub(crate) fn copy_buffer(
        &mut self,
        device: &vmmate_metal::Device,
        event: &SharedEvent,
        after: u64,
    ) -> Option<vmmate_metal::CommandBuffer> {
        static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *OFF.get_or_init(|| vmmate_brand::var("VMMATE_LAYER_COPY_QUEUE").is_ok_and(|v| v == "0"))
        {
            return None;
        }
        if self.queue.is_none() {
            self.queue = Some(device.new_queue().ok()?);
        }
        if self.done.is_none() {
            self.done = Some(device.new_shared_event().ok()?);
        }
        let mut cb = self.queue.as_ref()?.command_buffer();
        let _ = cb.encode_wait_timeout(event, after, GATE_TIMEOUT_S);
        Some(cb)
    }

    /// Signals the copy's number at the end of `cb` (encoded last, before its commit).
    pub(crate) fn done_in(&mut self, cb: &mut vmmate_metal::CommandBuffer) {
        if let Some(e) = &self.done {
            self.count += 1;
            cb.encode_signal(e, self.count);
        }
    }

    /// Executor buffers from now on wait until `event` (a layer feed's drawn event) reached
    /// `value`: the feed's draw of an image the app writes next (zero-copy presents).
    pub(crate) fn wait_draw(&mut self, event: SharedEvent, value: u64) {
        self.draws.retain(|(e, v, _)| e.signaled_value() < *v);
        match self.draws.iter_mut().find(|(e, _, _)| e.is(&event)) {
            Some(d) => d.1 = d.1.max(value),
            None => self
                .draws
                .push((event, value, [0; vmmate_gpucmd::asyncq::LANES])),
        }
    }

    /// Makes `cb` (a new executor command buffer of queue `lane`) wait for the copies
    /// committed so far.
    pub(crate) fn wait_in(&mut self, cb: &mut vmmate_metal::CommandBuffer, lane: usize) {
        let l = lane.min(self.waited.len() - 1);
        for (e, v, waited) in &mut self.draws {
            if *v > waited[l] {
                let _ = cb.encode_wait_timeout(e, *v, GATE_TIMEOUT_S);
                waited[l] = *v;
            }
        }
        if self.count > self.waited[l]
            && let Some(e) = &self.done
        {
            let _ = cb.encode_wait_timeout(e, self.count, GATE_TIMEOUT_S);
            self.waited[l] = self.count;
        }
        self.tiles.wait_in(cb, l);
        self.d12n.wait_in(cb, l);
    }

    /// The copy event and the copies committed so far (what an MTL4 group waits for).
    pub(crate) fn last(&self) -> Option<(&SharedEvent, u64)> {
        self.done.as_ref().map(|e| (e, self.count))
    }

    /// Makes `cb` wait for every copy still running, whether or not an executor buffer
    /// already waited: for a buffer committed *before* the one that waited (the batch's
    /// upload prologue), which would otherwise write a texture the copy still reads.
    /// (The prologue is a direct-queue buffer: hoisting is off while lane 1 is current.)
    pub(crate) fn wait_pending_in(&mut self, cb: &mut vmmate_metal::CommandBuffer) {
        if self.busy()
            && let Some(e) = &self.done
        {
            let _ = cb.encode_wait_timeout(e, self.count, GATE_TIMEOUT_S);
            self.waited[0] = self.count;
        }
        for (e, v, waited) in &mut self.draws {
            if e.signaled_value() < *v {
                let _ = cb.encode_wait_timeout(e, *v, GATE_TIMEOUT_S);
                waited[0] = *v;
            }
        }
        self.tiles.wait_pending_in(cb);
        self.d12n.wait_pending_in(cb);
    }

    /// A committed copy, or a feed draw of an image the app writes again, has not finished
    /// (CPU writes to what it reads must wait).
    pub(crate) fn busy(&self) -> bool {
        self.done
            .as_ref()
            .is_some_and(|e| e.signaled_value() < self.count)
            || self.has_pending_draws()
    }

    /// A feed fallback draw armed via [`Self::wait_draw`] has not yet completed.
    pub(crate) fn has_pending_draws(&self) -> bool {
        self.draws.iter().any(|(e, v, _)| e.signaled_value() < *v)
    }
}

/// Zero-copy window layer presents (`VMMATE_PRESENT_ZEROCOPY=1`, docs/designs/present-zerocopy.md):
/// a flip swap chain's presented texture goes to the layer's feed as an external slot
/// (`feed::post_external_after`, drawn once the frame's batch completed) instead of being
/// copied into a slot. A renamed buffer (D3D11, `FLIP_RENAME`) gets another texture of its ring
/// behind its id, its views re-pointed; a distinct buffer (D3D12, `FLIP_DISTINCT`) stays. Before
/// the app writes a buffer the feed may still draw, executor buffers wait for that draw on the
/// GPU (`LayerCopies::wait_draw`).
#[derive(Default)]
pub(crate) struct ZeroCopy {
    /// Per presented texture id.
    rings: HashMap<u32, Ring>,
    /// The buffer model of the Present being shown (`present_flags::flip`; taken by it).
    pub(crate) flip: u32,
    /// The mode as set by [`crate::Executor::set_present_zero_copy`] (None: the environment).
    pub(crate) forced: Option<u8>,
}

struct Ring {
    feed: Arc<crate::LayerFeed>,
    /// The textures that take turns behind the id; one for a distinct buffer.
    texs: Vec<Arc<vmmate_metal::Texture>>,
    /// The one the id names now.
    cur: usize,
    rename: bool,
    /// Views and UAVs cut from the id's texture (renamed rings): re-pointed at each rename.
    views: Vec<u32>,
    /// The views made of each ring texture, by view id and ring index (no
    /// new MTLTexture view per rename); emptied when a view of the id is made.
    made: HashMap<(u32, usize), Arc<vmmate_metal::Texture>>,
}

/// Textures per renamed ring: the presented one, the one the feed may still draw, and one free.
const RING: usize = 3;

/// `VMMATE_PRESENT_ZEROCOPY` (default 2): `2` (or unset, or anything else) flip swap
/// chains (D3D11/D3D10 of 2+ buffers, D3D12) and blt-model DISCARD ones; `1` flip swap chains only;
/// `0` copies (the kill switch).
pub(crate) fn zero_copy_mode() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        zero_copy_level(vmmate_brand::var("VMMATE_PRESENT_ZEROCOPY").ok().as_deref())
    })
}

fn zero_copy_level(v: Option<&str>) -> u8 {
    match v {
        Some("0") => 0,
        Some("1") => 1,
        _ => 2,
    }
}

#[cfg(test)]
mod zero_copy_level_tests {
    use super::zero_copy_level;

    #[test]
    fn default_on_with_a_kill_switch() {
        assert_eq!(zero_copy_level(None), 2);
        assert_eq!(zero_copy_level(Some("2")), 2);
        assert_eq!(zero_copy_level(Some("on")), 2);
        assert_eq!(zero_copy_level(Some("1")), 1);
        assert_eq!(zero_copy_level(Some("0")), 0);
    }
}

impl ZeroCopy {
    fn mode(&self) -> u8 {
        self.forced.unwrap_or_else(zero_copy_mode)
    }

    /// A view or UAV `view` of texture `id` was made.
    pub(crate) fn note_view(&mut self, id: u32, view: u32) {
        if let Some(r) = self.rings.get_mut(&id)
            && r.rename
        {
            r.views.push(view);
            // a view id may be reused for another view of the id: nothing made earlier holds
            r.made.clear();
        }
    }

    /// Texture `id` was destroyed (or its ring starts over): the feed lets go of its images.
    pub(crate) fn forget(&mut self, id: u32) {
        if let Some(r) = self.rings.remove(&id) {
            for t in &r.texs {
                r.feed.retire_external(t);
            }
        }
    }

    /// Rings showing in `feed`.
    pub(crate) fn shows_in(&self, feed: &Arc<crate::LayerFeed>) -> bool {
        self.rings.values().any(|r| Arc::ptr_eq(&r.feed, feed))
    }
}

/// Window layer presents drawn into the drawable inside the frame's own command buffer
/// (`VMMATE_PRESENT_INCB`, docs/designs/present-incb.md): a zero-copy Present takes the layer
/// feed's spare drawable ([`crate::feed::LayerFeed::take_spare`]) instead of posting the image.
#[derive(Default)]
pub(crate) struct InCbPresents {
    pipelines: LayerPipelines,
    /// The switch as set by [`crate::Executor::set_present_incb`] (None: the environment).
    pub(crate) forced: Option<bool>,
    /// The first in-CB present was logged (`VMMATE_GPU_PROFILE=1` only): the smoke's proof.
    pub(crate) logged: bool,
    /// RCAS weight as set by [`crate::Executor::set_present_incb_sharpness`] (None:
    /// [`layer_sharpness`], the feed thread's).
    pub(crate) sharp: Option<f32>,
}

/// `VMMATE_PRESENT_INCB` (default on): `0` posts every zero-copy image to the
/// feed thread as before (the kill switch); anything else, or unset, draws in the frame's buffer.
pub(crate) fn incb_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| incb_switch(vmmate_brand::var("VMMATE_PRESENT_INCB").ok().as_deref()))
}

fn incb_switch(v: Option<&str>) -> bool {
    v != Some("0")
}

#[cfg(test)]
mod incb_switch_tests {
    use super::incb_switch;

    #[test]
    fn default_on_with_a_kill_switch() {
        assert!(incb_switch(None));
        assert!(incb_switch(Some("1")));
        assert!(incb_switch(Some("off")));
        assert!(!incb_switch(Some("0")));
    }
}

/// Presents in flight (encoded, not yet published) before the next Present waits (without
/// `VMMATE_FRAME_LATENCY`; [`vmmate_gpucmd::latency`]).
pub const MAX_QUEUED: u64 = vmmate_gpucmd::latency::BASE_DEPTH;

/// The frame route's gated copies on a queue of their own (FQ1, `VMMATE_FRAME_COPY_QUEUE=1`;
/// rules and model: vmmate-gpucmd `copyq`). The render queue blits the presented rectangle
/// into a snapshot (one of [`copyq::SLOTS`]) at the end of the frame; the copy queue holds the
/// gated copy until the frame's batch ended (`ready`, also after a failure: copyq rule 6), then
/// runs it from the
/// snapshot, so the presenter thread's wake-up stalls only the copy queue. Each copy signals its
/// number on `done`.
#[derive(Default)]
pub(crate) struct FrameCopies {
    queue: Option<vmmate_metal::Queue>,
    done: Option<Arc<SharedEvent>>,
    ready: Option<Arc<SharedEvent>>,
    /// Whether the copy queue and its events were created (tried once; None: not yet).
    available: Option<bool>,
    /// Copies committed.
    count: u64,
    slots: copyq::Slots,
    /// Snapshot rings by (width, height, format), owned by the presented images' object ids.
    snapshots: copyq::SnapCache<(u32, u32, vmmate_metal::PixelFormat), Arc<vmmate_metal::Texture>>,
    /// The switch as set by [`crate::Executor::set_frame_copy_queue`] (None: the environment).
    pub(crate) forced: Option<bool>,
}

const _: () = assert!(
    copyq::SLOTS as u64 == vmmate_gpucmd::latency::MAX_DEPTH + 1 && copyq::MAX_QUEUED == MAX_QUEUED
);

impl FrameCopies {
    /// The switch (off by default): `VMMATE_FRAME_COPY_QUEUE`, or `copyq` in a
    /// `VMMATE_GPU_PASSES` list.
    fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| {
            copyq::switch(
                std::env::var("VMMATE_FRAME_COPY_QUEUE").ok().as_deref(),
                std::env::var("VMMATE_GPU_PASSES").ok().as_deref(),
            )
        })
    }

    /// Where a Present of `src` goes. Makes the queue and its events on first use; if creation
    /// fails, Presents keep the old route. `hung`: the GPU is known hung or the executor stopped;
    /// the old route fails fast (copyq rule 6).
    fn route(
        &mut self,
        device: &vmmate_metal::Device,
        src: &vmmate_metal::Texture,
        staged: bool,
        hung: bool,
    ) -> copyq::Route {
        if !self.forced.unwrap_or_else(Self::on) || src.samples() != 1 {
            return copyq::Route::Off;
        }
        if self.available.is_none() {
            let made = (|| {
                let queue = device.new_queue()?;
                let done = Arc::new(device.new_shared_event()?);
                let ready = Arc::new(device.new_shared_event()?);
                Ok::<_, String>((queue, done, ready))
            })();
            if let Err(e) = &made {
                eprintln!("vmmate-gpu: frame copy queue unavailable, old route: {e}");
            }
            self.available = Some(if let Ok((queue, done, ready)) = made {
                self.queue = Some(queue);
                self.done = Some(done);
                self.ready = Some(ready);
                true
            } else {
                false
            });
        }
        copyq::route(true, self.available == Some(true), staged, hung)
    }

    /// The presented image `id` was destroyed (its swap chain destroyed, or its buffers remade
    /// by a resize): frees the snapshot rings no other image uses.
    pub(crate) fn forget(&mut self, id: u32) {
        self.snapshots.forget(id);
    }

    /// Makes `cb` (a gated buffer on the render queue: a fallback Present) wait for every
    /// committed copy, so the gate event's `reached` of this Present never passes an earlier
    /// copy's `go` (copyq rule 5).
    fn wait_pending_in(&self, cb: &mut vmmate_metal::CommandBuffer) {
        if let Some(e) = &self.done
            && e.signaled_value() < self.count
        {
            let _ = cb.encode_wait_timeout(e, self.count, GATE_TIMEOUT_S);
        }
    }
}

/// Publication of a zero-copy Present (implemented by the sink, e.g. the frame seqlock).
pub trait Publish: Send {
    /// The GPU is about to write the destination: take the write lock (on the presenter
    /// thread; may block briefly, never on the GPU).
    fn begin(&mut self);
    /// The copy finished (`ok`) or its command buffer failed (the destination may hold a
    /// partial image); release the lock. Called exactly once after `begin`.
    fn end(self: Box<Self>, ok: bool);
}

/// Keeps a zero-copy destination mapped (owned however the sink likes).
pub type KeepAlive = Arc<dyn Any + Send + Sync>;

/// Where a zero-copy Present writes.
pub struct GpuTarget {
    pub(crate) base: *mut u8,
    pub(crate) len: usize,
    pub(crate) keep: KeepAlive,
    pub(crate) offset: usize,
    pub(crate) bytes_per_row: usize,
    pub(crate) src: (u32, u32, u32, u32),
    pub(crate) publish: Box<dyn Publish>,
    /// The GPU copies into a staging buffer of the executor and the presenter thread
    /// copies the rows into the memory ([`GpuTarget::staged`]).
    pub(crate) staged: bool,
    /// The texture is first drawn scaled into an image of the canvas size and `src` is a
    /// rectangle of that image ([`GpuTarget::scaled`], [`GpuTarget::fitted`]).
    pub(crate) scaled: Option<Scaled>,
    /// More rectangles of the texture (x, y, w, h), each copied to its own offset with the
    /// same row pitch ([`GpuTarget::with_pieces`]): the visible parts of a window that
    /// other windows partly cover. Never with `staged` or `scaled` (`check_copy`).
    pub(crate) extra: Vec<((u32, u32, u32, u32), usize)>,
}

/// A scaled Present: the texture is drawn into `image` (x, y, w, h) of a `canvas`-sized image,
/// the rest of the canvas black (letterbox / pillarbox bars), with the present filter
/// (`VMMATE_PRESENT_FILTER`, vmmate-upscale `PresentFilter`) or MetalFX spatial.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Scaled {
    pub(crate) canvas: (u32, u32),
    pub(crate) image: (u32, u32, u32, u32),
}

impl Scaled {
    /// The canvas has pixels outside the image (bars to clear).
    fn bars(&self) -> bool {
        self.image != (0, 0, self.canvas.0, self.canvas.1)
    }
}

// SAFETY: `base` is shared memory kept mapped by `keep` (contract of `GpuTarget::new`);
// the pointer is only handed to Metal, never dereferenced here.
unsafe impl Send for GpuTarget {}

impl GpuTarget {
    /// The presented texture's rectangle `src` (x, y, w, h) is copied to `base + offset`,
    /// rows `bytes_per_row` apart, as 4-byte pixels (the executor checks that the copy
    /// stays inside `len`).
    ///
    /// # Safety
    /// `base` is page-aligned and `len` a non-zero multiple of the page size; the range is
    /// mapped readable and writable for as long as `keep` (or a clone of it) is alive.
    /// The executor holds `keep` until the GPU is done with the memory.
    pub unsafe fn new(
        base: *mut u8,
        len: usize,
        keep: KeepAlive,
        offset: usize,
        bytes_per_row: usize,
        src: (u32, u32, u32, u32),
        publish: Box<dyn Publish>,
    ) -> GpuTarget {
        GpuTarget {
            base,
            len,
            keep,
            offset,
            bytes_per_row,
            src,
            publish,
            staged: false,
            scaled: None,
            extra: Vec::new(),
        }
    }

    /// The same Present copying `pieces` too: more rectangles `(x, y, w, h)` of the texture,
    /// each to byte `offset` of the target memory, rows `bytes_per_row` apart like the first.
    /// A window partly covered by other windows (Chromium's web-view child windows over its
    /// own) shows only its visible parts; the presenter publishes the whole Present once.
    /// Not combinable with [`GpuTarget::staged`] or [`GpuTarget::scaled`] (`check_copy`
    /// refuses it).
    pub fn with_pieces(mut self, pieces: Vec<((u32, u32, u32, u32), usize)>) -> GpuTarget {
        self.extra = pieces;
        self
    }

    /// The same Present of the texture drawn scaled to `width` x `height` (bilinear),
    /// `src` then being a rectangle of the scaled image: a window in an emulated display
    /// mode smaller than the screen covers more screen pixels than the app's back buffer.
    /// A size equal to the texture's copies it as it is.
    pub fn scaled(mut self, width: u32, height: u32) -> GpuTarget {
        self.scaled = Some(Scaled {
            canvas: (width, height),
            image: (0, 0, width, height),
        });
        self
    }

    /// The same Present of the texture drawn into `image` (x, y, w, h) of a `canvas`-sized
    /// image whose other pixels are black, `src` then being a rectangle of the canvas: a swap
    /// chain fitted into its window's client (DXGI ASPECT_RATIO_STRETCH) or a fullscreen
    /// window's letterbox bars (docs/designs/display-modes.md). The executor refuses an image
    /// that is empty or not inside the canvas.
    pub fn fitted(mut self, canvas: (u32, u32), image: (u32, u32, u32, u32)) -> GpuTarget {
        self.scaled = Some(Scaled { canvas, image });
        self
    }

    /// The same Present through a staging buffer: the GPU copies into memory the
    /// executor owns and the presenter thread copies the rows into the target (still
    /// asynchronous, ~1 ms per 8 MB on the presenter thread). For memory the GPU cannot
    /// use: a frame file that a 32-bit process without NX_COMPAT maps executable cannot
    /// be made resident by Metal.
    pub fn staged(mut self) -> GpuTarget {
        self.staged = true;
        self
    }
}

/// What the sink wants done with a Present.
pub enum Target {
    /// Read the texture back and hand the pixels to [`Sink::present`] (waits for the GPU).
    Cpu,
    /// Copy on the GPU into the given memory, asynchronously.
    Gpu(GpuTarget),
    /// Nothing to show (e.g. the window is entirely off its frame): drop the Present.
    Skip,
    /// Not now (`VMMATE_HEADLESS_FRAME_CAP=1`: a frame nobody reads takes one copy per
    /// refresh): the executor keeps the texture and asks the sink again once the instant
    /// passed ([`crate::Executor::present_deferred`], [`PresentInfo::deferred`]), unless a
    /// newer Present of the window comes first.
    Defer(std::time::Instant),
    /// Render the texture into a window's `CAMetalLayer` (a winemac desktop window's
    /// client-surface Metal view) and present the drawable when the GPU is done: no
    /// readback, no CPU copy. Single-sampled textures only.
    Layer(Arc<vmmate_metal::MetalLayer>),
    /// Both of the above for one Present: the layer, then the zero-copy target (PR1: an
    /// in-process layer another process hosts, whose window's frame file still gets a copy while
    /// the offer waits for its host and once a second while hosted). Falls back to the target
    /// alone where the layer cannot take the texture.
    Both(Arc<vmmate_metal::MetalLayer>, GpuTarget),
    /// Copy the texture into this feed (a window's frame feed, [`crate::LayerFeed::frame`]),
    /// whose thread shows it: performance mode interp's route for frame windows,
    /// where the feed's present stage generates and paces. Single-sampled textures only.
    Feed(Arc<crate::LayerFeed>),
}

/// Receives presented frames.
pub trait Sink {
    /// A frame read back to the CPU ([`Target::Cpu`]).
    fn present(&mut self, f: &crate::Frame<'_>);

    /// Asked first for every Present; `zero_copy` says whether the texture can go to a
    /// BGRX destination on the GPU (8-bit, single-sampled; RGBA gets red and blue swapped
    /// there). The default keeps the CPU path.
    fn target(&mut self, info: &PresentInfo) -> Target {
        let _ = info;
        Target::Cpu
    }

    /// An image to draw over a [`Target::Layer`] Present of `hwnd` (the frame-rate HUD,
    /// docs/designs/frame-metrics.md). Asked after `target`. The default: none.
    fn overlay(&mut self, hwnd: u64) -> Option<Overlay> {
        let _ = hwnd;
        None
    }

    /// Whether `hwnd`'s window is shown (asked after `target` for every Present that was
    /// not skipped): Presents to a hidden window do not keep the GPU clock up (`warm`).
    /// The default: shown.
    fn visible(&mut self, hwnd: u64) -> bool {
        let _ = hwnd;
        true
    }
}

/// A small BGRA8 image (tight rows, 4 bytes per pixel) drawn at (`x`, `y`) of a layer
/// Present, clipped to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Overlay {
    pub bgra: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub x: u32,
    pub y: u32,
}

/// The overlay's bytes in a texture of `format` (tight rows of `format`'s texels), or None
/// for a format it is not drawn on. 8-bit BGRA/RGBA back buffers: the bytes (RGBA with red and
/// blue swapped; sRGB members take the same bytes, which is what they show); the float and
/// 10-bit swap-chain formats (RGBA16F, including scRGB HDR where 1.0 is SDR white; RGB10A2;
/// RGBA16 unorm; RGBA32F) get each channel as its value / 255 in the texel's encoding.
pub(crate) fn overlay_bytes(o: &Overlay, format: vmmate_metal::PixelFormat) -> Option<Vec<u8>> {
    use vmmate_metal::PixelFormat as P;
    if o.bgra.len() != o.width as usize * o.height as usize * 4 {
        return None;
    }
    // (r, g, b, a) in 0..=1 per texel
    let rgba = || {
        o.bgra
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| [p[2], p[1], p[0], p[3]].map(|c| f32::from(c) / 255.0))
    };
    // the float formats are linear light (scRGB: 1.0 = SDR white): sRGB-decoded colours
    let linear = || {
        rgba().map(|[r, g, b, a]| {
            let l = |v: f32| {
                if v <= 0.04045 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            [l(r), l(g), l(b), a]
        })
    };
    match format {
        P::Rgba16Float => Some(
            linear()
                .flat_map(|c| c.map(crate::formats::f32_to_f16))
                .flat_map(u16::to_le_bytes)
                .collect(),
        ),
        P::Rgba16Unorm => Some(
            rgba()
                .flat_map(|c| c.map(|v| (v * 65535.0).round() as u16))
                .flat_map(u16::to_le_bytes)
                .collect(),
        ),
        P::Rgba32Float => Some(linear().flatten().flat_map(f32::to_le_bytes).collect()),
        P::Rgb10a2Unorm => Some(
            rgba()
                .map(|[r, g, b, a]| {
                    let q = |v: f32, max: f32| (v * max).round() as u32;
                    q(r, 1023.0) | q(g, 1023.0) << 10 | q(b, 1023.0) << 20 | q(a, 3.0) << 30
                })
                .flat_map(u32::to_le_bytes)
                .collect(),
        ),
        P::Bgra8Unorm | P::Bgra8UnormSrgb => Some(o.bgra.clone()),
        P::Rgba8Unorm | P::Rgba8UnormSrgb => Some(
            o.bgra
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|p| [p[2], p[1], p[0], p[3]])
                .collect(),
        ),
        _ => None,
    }
}

/// The part of the overlay inside a `w` x `h` image: (x, y, width, height), or None.
pub(crate) fn overlay_box(o: &Overlay, w: u32, h: u32) -> Option<(u32, u32, u32, u32)> {
    if o.x >= w || o.y >= h || o.width == 0 || o.height == 0 {
        return None;
    }
    Some((o.x, o.y, o.width.min(w - o.x), o.height.min(h - o.y)))
}

/// A Present, as the sink sees it before choosing the path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PresentInfo {
    pub hwnd: u64,
    pub width: u32,
    pub height: u32,
    pub sync_interval: u32,
    pub zero_copy: bool,
    /// The only part of the texture (x, y, w, h; non-empty, inside it) that changed since
    /// the previous Present of this swap chain (protocol 1.2 `PresentRegion`, from DXGI
    /// `Present1` dirty rects). None: assume everything changed. A zero-copy sink whose
    /// memory still holds the previous Present may copy just this region.
    pub dirty: Option<(u32, u32, u32, u32)>,
    /// The executor's cumulative draws that waited for (or built) their pipeline at first
    /// use, and draws skipped instead (`VMMATE_SKIP_DRAW`): the frame metrics' compile-wait
    /// frames (docs/designs/zero-stutter.md).
    pub compile_waits: u64,
    pub skipped_draws: u64,
    /// How an image of another size than the window's client is shown
    /// (`vmmate_gpucmd::cmd::present_flags` SCALE_*: from the Present's flags).
    pub scaling: u32,
    /// A Present the sink deferred ([`Target::Defer`]), asked again: the same image, not a new
    /// frame (`dirty` None).
    pub deferred: bool,
    /// The texture (or the one its view was cut from) is shared with another executor
    /// (`shared::SHARED`), which may write it while a deferral waits: never deferred.
    pub shared: bool,
}

/// A closure is a CPU-path sink.
pub(crate) struct FnSink<'a, 'f>(pub(crate) &'a mut (dyn FnMut(&crate::Frame<'_>) + 'f));

impl Sink for FnSink<'_, '_> {
    fn present(&mut self, f: &crate::Frame<'_>) {
        (self.0)(f)
    }
}

/// No-copy buffers over sink memory, by base address: one per window frame mapping,
/// kept with the mapping's keep-alive (a buffer must never outlive its memory).
#[derive(Default)]
pub(crate) struct TargetBuffers {
    map: HashMap<usize, Cached>,
    /// Staging buffers of staged Presents, reused once no Present holds them.
    staging: Vec<Arc<Buffer>>,
}

/// A no-copy buffer and what keeps its memory mapped. Fields drop in order: the buffer
/// goes before the memory under it.
struct Cached {
    buffer: Arc<Buffer>,
    len: usize,
    keep: KeepAlive,
}

/// Mappings cached at most (each holds its memory mapped).
const MAX_BUFFERS: usize = 16;

impl TargetBuffers {
    /// The buffer over `t`'s memory, created on first use.
    pub(crate) fn get(
        &mut self,
        device: &vmmate_metal::Device,
        t: &GpuTarget,
    ) -> Result<Arc<Buffer>, String> {
        let key = t.base as usize;
        if let Some(c) = self.map.get(&key)
            && c.len == t.len
            && Arc::ptr_eq(&c.keep, &t.keep)
        {
            return Ok(c.buffer.clone());
        }
        // Mappings only we still hold (their window is gone) are released first.
        self.map.retain(|_, c| Arc::strong_count(&c.keep) > 1);
        if self.map.len() >= MAX_BUFFERS {
            self.map.clear();
        }
        // SAFETY: `GpuTarget::new`'s contract: page-aligned, page-multiple range, mapped
        // while `keep` lives; the cache entry holds `keep` as long as the buffer, and every
        // Present using the buffer holds its own clone until the GPU is done.
        let buffer = Arc::new(unsafe { device.new_buffer_no_copy(t.base, t.len) }?);
        let c = Cached {
            buffer: buffer.clone(),
            len: t.len,
            keep: t.keep.clone(),
        };
        self.map.insert(key, c);
        Ok(buffer)
    }

    /// A staging buffer of at least `len` bytes that no queued Present uses.
    fn staging(
        &mut self,
        device: &vmmate_metal::Device,
        len: usize,
    ) -> Result<Arc<Buffer>, String> {
        if let Some(b) = self
            .staging
            .iter()
            .find(|b| Arc::strong_count(b) == 1 && b.len() >= len)
        {
            return Ok(b.clone());
        }
        // at most a handful: the deepest queue in flight plus one being encoded
        if self.staging.len() > vmmate_gpucmd::latency::MAX_DEPTH as usize + 1 {
            self.staging.retain(|b| Arc::strong_count(b) > 1);
        }
        let b = Arc::new(device.new_buffer(len)?);
        self.staging.push(b.clone());
        Ok(b)
    }
}

/// The CPU half of a staged Present: rows of `row` bytes from the staging buffer (tightly
/// packed) to `dst`, `dst_stride` bytes apart.
pub(crate) struct StagedCopy {
    buf: Arc<Buffer>,
    row: usize,
    rows: usize,
    dst: *mut u8,
    dst_stride: usize,
}

// SAFETY: `dst` points into the target memory the job's keep-alive holds mapped; only
// the presenter thread writes it, after the GPU finished the staging copy.
unsafe impl Send for StagedCopy {}

impl StagedCopy {
    fn copy(&self) {
        vmmate_bstats::unix::add(
            vmmate_bstats::col::COPY_BYTES,
            (self.rows * self.row) as u64,
        );
        vmmate_bstats::unix::add(
            vmmate_bstats::col::COPY_PRESENT_BYTES,
            (self.rows * self.row) as u64,
        );
        let src = self.buf.contents().cast_const();
        for y in 0..self.rows {
            // SAFETY: the staging buffer holds `rows` rows of `row` bytes (sized at
            // encoding) and the destination range was checked against the target memory
            // (`check_copy`); the two never overlap.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    src.add(y * self.row),
                    self.dst.add(y * self.dst_stride),
                    self.row,
                );
            }
        }
    }
}

/// One encoded Present, handed to the presenter thread.
pub(crate) struct Job {
    pub(crate) reached: u64,
    /// The command buffer waits at the gate (a copy into a reader's memory). False: nothing
    /// to lock out (a layer present's mailbox copy); the presenter only counts its completion.
    pub(crate) gated: bool,
    pub(crate) completion: Completion,
    /// None: the copy was not encoded (only release the GPU).
    pub(crate) publish: Option<Box<dyn Publish>>,
    pub(crate) keep: Vec<KeepAlive>,
    /// A staged Present's CPU copy (done before publishing).
    pub(crate) staged: Option<StagedCopy>,
    /// A copy-queue Present (FQ1): its frame's batch.
    pub(crate) queued: Option<Queued>,
}

/// The frame a copy-queue Present copies (vmmate-gpucmd `copyq`).
pub(crate) struct Queued {
    /// The frame's batch: the render-queue buffer that blits the snapshot and signals `ready`
    /// (None: unreachable, it was just committed).
    frame: Option<Completion>,
    /// The snapshot blit was encoded (else the copy reads another frame: not published).
    snapped: bool,
}

/// Presents completed so far (published or failed), for throttling.
#[derive(Default)]
struct Done {
    count: Mutex<u64>,
    cv: Condvar,
    /// Submit-to-publish times by depth (`VMMATE_FRAME_LATENCY` on only).
    latency: Mutex<vmmate_gpucmd::latency::Latency>,
}

/// When a Present was submitted and at what depth (`VMMATE_FRAME_LATENCY` on only).
type Stamp = Option<(std::time::Instant, u64)>;

/// The presenter thread and the gate event (`reached` = 2k - 1, `go` = 2k for the k-th
/// Present).
pub(crate) struct Presenter {
    event: Arc<SharedEvent>,
    /// The k-th Present's command buffer sets it to k as its last command (P-1): the presenter
    /// thread waits for completion in the kernel instead of polling the buffer's status.
    finished: Arc<SharedEvent>,
    issued: u64,
    /// Keeps the presenter thread's waits to their short limits; set by `Drop`, or by
    /// [`Self::submit`] on a thread that is closing.
    closing: Arc<AtomicBool>,
    tx: Option<Sender<(Job, Stamp)>>,
    thread: Option<std::thread::JoinHandle<()>>,
    done: Arc<Done>,
    /// The queue depth (LQ1) and the previous Present's submission.
    policy: vmmate_gpucmd::latency::Policy,
    last_submit: Option<std::time::Instant>,
    /// RGBA -> BGRA fix-up kernel (compiled on first use).
    swap: Option<Arc<ComputePipeline>>,
    /// Scaled presents: the pipelines by pixel format and filter, and the image they draw into.
    scale_pipelines:
        HashMap<(vmmate_metal::PixelFormat, PresentFilter), Arc<vmmate_metal::RenderPipeline>>,
    scale_image: Option<Arc<vmmate_metal::Texture>>,
    /// MetalFX spatial for Presents scaled up (`VMMATE_UPSCALE` spatial or temporal): the
    /// scaler and its private image; `fx_failed` once MetalFX refused (bilinear from then).
    fx: Option<vmmate_metal::SpatialScaler>,
    fx_image: Option<Arc<vmmate_metal::Texture>>,
    fx_failed: bool,
    /// `VMMATE_PERFMODE_SCALER=fused`: the kernel that filters a scaled-up Present straight
    /// into the frame's memory (compiled on first use).
    fused: Option<Arc<ComputePipeline>>,
    /// The fused kernel failed to build once: not tried again (the MetalFX/draw path instead).
    fused_failed: bool,
}

impl Presenter {
    pub(crate) fn new(device: &vmmate_metal::Device) -> Result<Presenter, String> {
        let event = Arc::new(device.new_shared_event()?);
        let finished = Arc::new(device.new_shared_event()?);
        let (tx, rx) = channel();
        let done = Arc::new(Done::default());
        let closing = Arc::new(AtomicBool::new(false));
        let (ev, fin, d, close) = (
            event.clone(),
            finished.clone(),
            done.clone(),
            closing.clone(),
        );
        let thread = std::thread::Builder::new()
            .name("vmmate-present".into())
            .spawn(move || {
                vmmate_metal::hold::set_closing(Some(close));
                user_interactive();
                run(&ev, &fin, &rx, &d)
            })
            .map_err(|e| format!("presenter thread: {e}"))?;
        Ok(Presenter {
            event,
            finished,
            issued: 0,
            closing,
            tx: Some(tx),
            thread: Some(thread),
            done,
            policy: vmmate_gpucmd::latency::Policy::new(vmmate_gpucmd::latency::Mode::parse(
                vmmate_brand::var(vmmate_gpucmd::latency::ENV)
                    .ok()
                    .as_deref(),
            )),
            last_submit: None,
            swap: None,
            scale_pipelines: HashMap::new(),
            scale_image: None,
            fx: None,
            fx_image: None,
            fx_failed: false,
            fused: None,
            fused_failed: false,
        })
    }

    /// The gate event and the (reached, go) values for the next Present.
    pub(crate) fn next_gate(&mut self) -> (Arc<SharedEvent>, u64, u64) {
        self.issued += 1;
        (self.event.clone(), 2 * self.issued - 1, 2 * self.issued)
    }

    /// Encodes the Present whose gate value is `reached` setting [`Self::finished`] to its number
    /// (the presenter thread's kernel wait); last in its command buffer.
    pub(crate) fn encode_finish(&self, cb: &mut vmmate_metal::CommandBuffer, reached: u64) {
        cb.encode_signal(&self.finished, reached.div_ceil(2));
    }

    /// The queue depth policy from now on (LQ1; tests pin it instead of reading the
    /// environment).
    pub(crate) fn set_latency_mode(&mut self, mode: vmmate_gpucmd::latency::Mode) {
        self.policy = vmmate_gpucmd::latency::Policy::new(mode);
    }

    /// Hands an encoded (committed) Present to the presenter thread, then waits while
    /// more than the queue depth ([`MAX_QUEUED`], or the LQ1 policy's) are outstanding.
    pub(crate) fn submit(&mut self, job: Job) {
        let timed = self.policy.mode() != vmmate_gpucmd::latency::Mode::Off;
        let depth = self.policy.depth();
        let start = timed.then(std::time::Instant::now);
        if let Some(tx) = &self.tx
            && tx.send((job, start.map(|t| (t, depth)))).is_err()
        {
            // The thread is gone (it cannot panic by design): nothing will release the
            // GPU, so do it here; publication is lost.
            self.event.signal(2 * self.issued);
        }
        let queued;
        {
            let Ok(mut n) = self.done.count.lock() else {
                return;
            };
            queued = self.issued.saturating_sub(*n + 1);
            while vmmate_gpucmd::latency::must_wait(*n, depth, self.issued) {
                if vmmate_metal::hold::closing() {
                    self.closing.store(true, Ordering::Release);
                }
                match self.done.cv.wait_timeout(n, Duration::from_secs(1)) {
                    Ok((g, _)) => n = g,
                    Err(_) => return,
                }
            }
        }
        if let Some(start) = start {
            self.record(start, queued);
        }
    }

    /// LQ1: feeds the policy one Present submitted at `start` behind `queued` unpublished
    /// ones (the wait for room ended now) and logs its summary line when one is due.
    fn record(&mut self, start: std::time::Instant, queued: u64) {
        let interval = self
            .last_submit
            .map_or(Duration::ZERO, |l| start.saturating_duration_since(l));
        self.last_submit = Some(start);
        self.policy.on_present(vmmate_gpucmd::latency::Sample {
            interval,
            throttle: start.elapsed(),
            queued,
        });
        if !self.policy.summary_due() {
            return;
        }
        let lat = self
            .done
            .latency
            .lock()
            .map(|mut l| std::mem::take(&mut *l))
            .unwrap_or_default();
        if let Some(line) = self.policy.summary(&lat) {
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "vmmate-gpu: {line}");
        }
    }

    /// Presents published (or failed) so far.
    pub(crate) fn completed(&self) -> u64 {
        self.done.count.lock().map(|n| *n).unwrap_or(0)
    }

    /// Waits (at most `timeout`) until `n` Presents completed; whether they did.
    pub(crate) fn wait_completed(&self, n: u64, timeout: Duration) -> bool {
        let Ok(g) = self.done.count.lock() else {
            return false;
        };
        if *g >= n {
            return true;
        }
        let t0 = vmmate_metal::timing::start();
        let r = self
            .done
            .cv
            .wait_timeout_while(g, timeout, |c| *c < n)
            .is_ok_and(|(c, _)| *c >= n);
        vmmate_metal::timing::waited(t0);
        r
    }

    /// The image a scaled Present draws into (`w` x `h`, `format`; reused while those
    /// match: Presents on one queue run in order and Metal orders the draw after the
    /// previous copy out of it) and its pipeline.
    fn scale_target(
        &mut self,
        device: &vmmate_metal::Device,
        format: vmmate_metal::PixelFormat,
        filter: PresentFilter,
        (w, h): (u32, u32),
    ) -> Result<
        (
            Arc<vmmate_metal::Texture>,
            Arc<vmmate_metal::RenderPipeline>,
        ),
        String,
    > {
        let pipeline = match self.scale_pipelines.get(&(format, filter)) {
            Some(p) => p.clone(),
            None => {
                let lib = device.compile(SCALE_MSL)?;
                let fragment = match filter {
                    PresentFilter::Nearest => "scale_nearest",
                    PresentFilter::Bicubic => "scale_bicubic",
                    PresentFilter::Linear | PresentFilter::Auto => "scale_linear",
                };
                let (vs, fs) = (lib.function("scale_vs")?, lib.function(fragment)?);
                let p = Arc::new(device.new_render_pipeline(&vmmate_metal::PipelineDesc {
                    vertex: &vs,
                    fragment: Some(&fs),
                    colors: &[Some(format)],
                    depth: None,
                    blend: &[],
                    alpha_to_coverage: false,
                    samples: 1,
                    input_primitive: None,
                    attributes: &[],
                    layouts: &[],
                })?);
                self.scale_pipelines.insert((format, filter), p.clone());
                p
            }
        };
        let reuse = self
            .scale_image
            .as_ref()
            .filter(|t| t.width() == w && t.height() == h && t.format() == format);
        let image = match reuse {
            Some(t) => t.clone(),
            None => {
                let t = Arc::new(device.new_texture_2d(
                    format,
                    w,
                    h,
                    vmmate_metal::TextureUsage::RENDER_TARGET
                        | vmmate_metal::TextureUsage::SHADER_READ,
                    vmmate_metal::StorageMode::Private,
                )?);
                self.scale_image = Some(t.clone());
                t
            }
        };
        Ok((image, pipeline))
    }

    /// `src` upscaled to `size` by MetalFX spatial (same format), or None when MetalFX
    /// cannot (no MetalFX, a format it refuses: logged once, the bilinear draw instead).
    fn fx_scale(
        &mut self,
        device: &vmmate_metal::Device,
        cb: &mut vmmate_metal::CommandBuffer,
        src: &vmmate_metal::Texture,
        size: (u32, u32),
    ) -> Option<Arc<vmmate_metal::Texture>> {
        if self.fx_failed {
            return None;
        }
        let desc = vmmate_metal::SpatialDesc {
            color: src.format(),
            output: src.format(),
            input: (src.width(), src.height()),
            output_size: size,
            mode: vmmate_metal::ColorMode::Perceptual,
        };
        let r = (|| -> Result<Arc<vmmate_metal::Texture>, String> {
            if self.fx.as_ref().is_none_or(|s| *s.desc() != desc) {
                self.fx = None;
                self.fx = Some(vmmate_metal::SpatialScaler::new(device, &desc)?);
            }
            let Some(fx) = self.fx.as_mut() else {
                return Err("no spatial scaler".into());
            };
            let usage = fx.output_usage() | vmmate_metal::TextureUsage::SHADER_READ;
            let reuse = self.fx_image.as_ref().filter(|t| {
                (t.width(), t.height()) == size
                    && t.format() == desc.output
                    && t.usage().contains(usage)
            });
            let image = match reuse {
                Some(t) => t.clone(),
                None => {
                    let t = Arc::new(device.new_texture_2d(
                        desc.output,
                        size.0,
                        size.1,
                        usage,
                        vmmate_metal::StorageMode::Private,
                    )?);
                    self.fx_image = Some(t.clone());
                    t
                }
            };
            fx.encode(cb, src, &image, desc.input)?;
            Ok(image)
        })();
        match r {
            Ok(t) => Some(t),
            Err(e) => {
                eprintln!("vmmate-gpu: MetalFX spatial present upscaling off: {e}");
                self.fx_failed = true;
                self.fx = None;
                None
            }
        }
    }

    /// The fused scale-into-frame kernel ([`encode_scale_into`]), compiled on first use with the
    /// process's RCAS weight ([`build_fused`]).
    fn fused_kernel(
        &mut self,
        device: &vmmate_metal::Device,
    ) -> Result<Arc<ComputePipeline>, String> {
        if let Some(k) = &self.fused {
            return Ok(k.clone());
        }
        if self.fused_failed {
            return Err("the fused kernel failed to build earlier".into());
        }
        let built = build_fused(
            device,
            vmmate_upscale::profile::Profile::current().sharpness(),
        );
        match built {
            Ok(k) => {
                let k = Arc::new(k);
                self.fused = Some(k.clone());
                Ok(k)
            }
            Err(e) => {
                self.fused_failed = true;
                Err(e)
            }
        }
    }

    /// The red/blue swap kernel, compiled on first use (RGBA swap chains only).
    fn swap_kernel(
        &mut self,
        device: &vmmate_metal::Device,
    ) -> Result<Arc<ComputePipeline>, String> {
        if let Some(k) = &self.swap {
            return Ok(k.clone());
        }
        let lib = device.compile(SWAP_RB_MSL)?;
        let k = Arc::new(device.new_compute_pipeline(&lib.function("swap_rb")?)?);
        self.swap = Some(k.clone());
        Ok(k)
    }
}

/// [`encode_scale_into`]'s kernel (`VMMATE_PERFMODE_SCALER=fused`, performance mode's default):
/// one thread per destination pixel of the visible rectangle samples the app's texture (nearest,
/// bilinear or the same 5-tap Catmull-Rom as [`SCALE_MSL`]), and for the filtered ones sharpens
/// it with [`RCAS_MSL`] against four bilinear neighbours one output pixel away (the Catmull-Rom
/// centre first clamped to their range, so the sharpening never adds ringing: PM3), writes black
/// outside the image (the bars), re-encodes an sRGB texture to its stored bytes and packs BGRA by
/// channel name into the frame's memory. Compiled after `SHARP` and [`RCAS_MSL`]
/// ([`Presenter::fused_kernel`]).
const SCALE_INTO_MSL: &str =
    "struct Fit { uint pitch; uint w; uint h; uint x; uint y; uint ix; uint iy; uint iw; uint ih;
             uint filter; uint srgb; uint pad; };
static float4 bicubic(texture2d<float> src, sampler s, float2 uv) {
    float2 size = float2(src.get_width(), src.get_height());
    float2 p = uv * size;
    float2 t1 = floor(p - 0.5) + 0.5;
    float2 f = p - t1;
    float2 w0 = f * (-0.5 + f * (1.0 - 0.5 * f));
    float2 w1 = 1.0 + f * f * (-2.5 + 1.5 * f);
    float2 w2 = f * (0.5 + f * (2.0 - 1.5 * f));
    float2 w3 = f * f * (-0.5 + 0.5 * f);
    float2 w12 = w1 + w2;
    float2 t12 = (t1 + w2 / w12) / size;
    float2 t0 = (t1 - 1.0) / size;
    float2 t3 = (t1 + 2.0) / size;
    float4 c = src.sample(s, float2(t12.x, t0.y), level(0)) * (w12.x * w0.y)
             + src.sample(s, float2(t0.x, t12.y), level(0)) * (w0.x * w12.y)
             + src.sample(s, t12, level(0)) * (w12.x * w12.y)
             + src.sample(s, float2(t3.x, t12.y), level(0)) * (w3.x * w12.y)
             + src.sample(s, float2(t12.x, t3.y), level(0)) * (w12.x * w3.y);
    float wsum = w12.x * w0.y + w0.x * w12.y + w12.x * w12.y + w3.x * w12.y + w12.x * w3.y;
    return saturate(c / wsum);
}
kernel void scale_into(device uint *px [[buffer(0)]], constant Fit &f [[buffer(1)]],
                       texture2d<float> src [[texture(0)]],
                       uint2 g [[thread_position_in_grid]]) {
    if (g.x >= f.w || g.y >= f.h) return;
    constexpr sampler lin(filter::linear, address::clamp_to_edge, coord::normalized);
    constexpr sampler near(filter::nearest, address::clamp_to_edge, coord::normalized);
    float2 c = float2(g + uint2(f.x, f.y)) + 0.5;
    float2 o = float2(f.ix, f.iy);
    float2 s = float2(f.iw, f.ih);
    float4 v = float4(0.0, 0.0, 0.0, 1.0);
    if (all(c >= o) && all(c < o + s)) {
        float2 uv = (c - o) / s;
        v = f.filter == 0 ? src.sample(near, uv, level(0))
          : f.filter == 1 ? src.sample(lin, uv, level(0))
          : bicubic(src, lin, uv);
        if (f.filter != 0 && SHARP > 0.0) {
            float2 d = 1.0 / s;
            float3 nn = src.sample(lin, uv - float2(0.0, d.y), level(0)).rgb;
            float3 ns = src.sample(lin, uv + float2(0.0, d.y), level(0)).rgb;
            float3 nw = src.sample(lin, uv - float2(d.x, 0.0), level(0)).rgb;
            float3 ne = src.sample(lin, uv + float2(d.x, 0.0), level(0)).rgb;
            float3 cc = clamp(v.rgb, min(min(nn, ns), min(nw, ne)), max(max(nn, ns), max(nw, ne)));
            if (f.srgb != 0) {
                float3 r = rcas(sqrt(cc), sqrt(nn), sqrt(ns), sqrt(ne), sqrt(nw), SHARP);
                v.rgb = r * r;
            } else {
                v.rgb = rcas(cc, nn, ns, ne, nw, SHARP);
            }
        }
    }
    v = saturate(v);
    if (f.srgb != 0) {
        float3 l = v.rgb;
        v.rgb = select(1.055 * powr(l, 1.0 / 2.4) - 0.055, l * 12.92, l <= 0.0031308);
    }
    uint4 b = uint4(rint(v * 255.0));
    px[g.y * f.pitch + g.x] = b.b | (b.g << 8) | (b.r << 16) | (b.a << 24);
}
";
/// Draws the presented texture over the viewport (one triangle; the viewport is the scaled
/// Present's image rect inside its canvas): nearest, bilinear or Catmull-Rom bicubic. Same
/// format in and out, so the bytes keep their channel order (and an sRGB pair filters in
/// linear light). Bicubic is the 5-tap form (bilinear weights fold the inner 2x2, the four
/// corner taps are dropped: Jimenez, "Filmic SMAA", SIGGRAPH 2016), saturated against
/// overshoot: about 0.9 ms for a 3420x2214 image on M1 where 16 taps cost about 3 ms.
const SCALE_MSL: &str = "#include <metal_stdlib>
using namespace metal;
struct V { float4 pos [[position]]; float2 uv; };
vertex V scale_vs(uint id [[vertex_id]]) {
    float2 p = float2((id << 1) & 2, id & 2);
    V v;
    v.pos = float4(p * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    v.uv = p;
    return v;
}
fragment float4 scale_linear(V in [[stage_in]], texture2d<float> src [[texture(0)]]) {
    constexpr sampler s(filter::linear, address::clamp_to_edge);
    return src.sample(s, in.uv);
}
fragment float4 scale_nearest(V in [[stage_in]], texture2d<float> src [[texture(0)]]) {
    constexpr sampler s(filter::nearest, address::clamp_to_edge);
    return src.sample(s, in.uv);
}
fragment float4 scale_bicubic(V in [[stage_in]], texture2d<float> src [[texture(0)]]) {
    constexpr sampler s(filter::linear, address::clamp_to_edge);
    float2 size = float2(src.get_width(), src.get_height());
    float2 p = in.uv * size;
    float2 t1 = floor(p - 0.5) + 0.5;
    float2 f = p - t1;
    float2 w0 = f * (-0.5 + f * (1.0 - 0.5 * f));
    float2 w1 = 1.0 + f * f * (-2.5 + 1.5 * f);
    float2 w2 = f * (0.5 + f * (2.0 - 1.5 * f));
    float2 w3 = f * f * (-0.5 + 0.5 * f);
    float2 w12 = w1 + w2;
    float2 t12 = (t1 + w2 / w12) / size;
    float2 t0 = (t1 - 1.0) / size;
    float2 t3 = (t1 + 2.0) / size;
    float4 c = src.sample(s, float2(t12.x, t0.y)) * (w12.x * w0.y)
             + src.sample(s, float2(t0.x, t12.y)) * (w0.x * w12.y)
             + src.sample(s, t12) * (w12.x * w12.y)
             + src.sample(s, float2(t3.x, t12.y)) * (w3.x * w12.y)
             + src.sample(s, float2(t12.x, t3.y)) * (w12.x * w3.y);
    float wsum = w12.x * w0.y + w0.x * w12.y + w12.x * w12.y + w3.x * w12.y + w12.x * w3.y;
    return saturate(c / wsum);
}
";

/// Swaps bytes 0 and 2 of every 32-bit pixel in a `w` x `h` rectangle of 4-byte pixels
/// (rows `pitch` words apart): RGBA as copied from the texture -> BGRA for the frame.
const SWAP_RB_MSL: &str = "#include <metal_stdlib>
using namespace metal;
struct Rect { uint pitch; uint w; uint h; uint pad; };
kernel void swap_rb(device uint *px [[buffer(0)]], constant Rect &r [[buffer(1)]],
                    uint2 g [[thread_position_in_grid]]) {
    if (g.x >= r.w || g.y >= r.h) return;
    device uint *p = px + g.y * r.pitch + g.x;
    uint v = *p;
    *p = (v & 0xff00ff00u) | ((v >> 16) & 0xffu) | ((v & 0xffu) << 16);
}
";

/// Threadgroup edge of the swap kernel (16 x 16 = 256 threads: within every Apple GPU's
/// limit, a multiple of the 32-wide SIMD groups).
const SWAP_GROUP: u32 = 16;

/// Encodes the swap over the `w` x `h` pixels at byte `offset` of `buf` (rows
/// `bytes_per_row` apart, both multiples of 4, the range checked by the caller).
fn encode_swap_rb(
    cb: &mut vmmate_metal::CommandBuffer,
    k: &ComputePipeline,
    buf: &Buffer,
    offset: usize,
    bytes_per_row: usize,
    (w, h): (u32, u32),
) -> Result<(), String> {
    let pitch = u32::try_from(bytes_per_row / 4).map_err(|_| "row pitch too large")?;
    let mut rect = [0u8; 16];
    for (i, v) in [pitch, w, h, 0].into_iter().enumerate() {
        rect[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    let e = cb.compute();
    e.set_pipeline(k);
    e.set_buffer(0, buf, offset)?;
    e.set_bytes(1, &rect)?;
    e.dispatch(
        (w.div_ceil(SWAP_GROUP), h.div_ceil(SWAP_GROUP), 1),
        (SWAP_GROUP, SWAP_GROUP, 1),
    );
    Ok(())
}

/// `SCALE_INTO_MSL`'s filter codes.
fn filter_code(f: PresentFilter) -> u32 {
    match f {
        PresentFilter::Nearest => 0,
        PresentFilter::Linear => 1,
        PresentFilter::Bicubic | PresentFilter::Auto => 2,
    }
}

/// The fused kernel ([`SCALE_INTO_MSL`]) with RCAS weight `sharp` (0: plain Catmull-Rom, no
/// clamp; the process's weight is [`vmmate_upscale::profile::Profile::sharpness`]).
fn build_fused(device: &vmmate_metal::Device, sharp: f32) -> Result<ComputePipeline, String> {
    let lib = device.compile(&format!(
        "#include <metal_stdlib>\nusing namespace metal;\nconstant float SHARP = {sharp:?};\n{RCAS_MSL}{SCALE_INTO_MSL}"
    ))?;
    device.new_compute_pipeline(&lib.function("scale_into")?)
}

/// Filters `src` drawn into `image` (x, y, w, h) of the canvas straight into the BGRX pixels of
/// `buf`: the canvas rectangle `rect` (x, y, w, h) goes to byte `offset`, rows
/// `bytes_per_row` apart (both multiples of 4, the range checked by `check_copy`). Canvas pixels
/// outside `image` are black (the bars). One pass replaces the scaled image, its blit into the
/// buffer and the red/blue swap: the kernel reads channels by name and packs them as BGRA, and
/// re-encodes an sRGB texture (sampled as linear light) to the bytes the plain copy would show.
#[allow(
    clippy::too_many_arguments,
    reason = "the kernel's buffer, destination rectangle, image placement and filter are separate inputs"
)]
fn encode_scale_into(
    cb: &mut vmmate_metal::CommandBuffer,
    k: &ComputePipeline,
    src: &vmmate_metal::Texture,
    buf: &Buffer,
    offset: usize,
    bytes_per_row: usize,
    rect: (u32, u32, u32, u32),
    image: (u32, u32, u32, u32),
    filter: PresentFilter,
) -> Result<(), String> {
    use vmmate_metal::PixelFormat as P;
    let pitch = u32::try_from(bytes_per_row / 4).map_err(|_| "row pitch too large")?;
    let srgb = matches!(src.format(), P::Bgra8UnormSrgb | P::Rgba8UnormSrgb);
    let (x, y, w, h) = rect;
    let words = [
        pitch,
        w,
        h,
        x,
        y,
        image.0,
        image.1,
        image.2,
        image.3,
        filter_code(filter),
        u32::from(srgb),
        0,
    ];
    let mut args = [0u8; 48];
    for (i, v) in words.into_iter().enumerate() {
        args[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    let mut side = SWAP_GROUP;
    while side > 1 && (side * side) as usize > k.max_threads() {
        side /= 2;
    }
    let e = cb.compute();
    e.set_pipeline(k);
    e.set_buffer(0, buf, offset)?;
    e.set_bytes(1, &args)?;
    e.set_texture(0, src);
    e.dispatch((w.div_ceil(side), h.div_ceil(side), 1), (side, side, 1));
    Ok(())
}

impl Drop for Presenter {
    fn drop(&mut self) {
        // Closing keeps the presenter's waits to their short limits so joining stays bounded.
        self.closing.store(true, Ordering::Release);
        // The thread finishes every queued Present (each releases its GPU wait), then
        // sees the channel closed.
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Checks that `t.src` lies inside `src` and the copy inside the target memory.
fn check_copy(
    src: &vmmate_metal::Texture,
    t: &GpuTarget,
    swap_rb: bool,
) -> Result<(), &'static str> {
    let (iw, ih) = t.scaled.map_or((src.width(), src.height()), |s| s.canvas);
    if let Some(s) = t.scaled {
        let (cw, ch) = s.canvas;
        if cw == 0 || ch == 0 || cw > 16384 || ch > 16384 {
            return Err("present scaled size out of range");
        }
        let (x, y, w, h) = s.image;
        if w == 0
            || h == 0
            || x.checked_add(w).is_none_or(|r| r > cw)
            || y.checked_add(h).is_none_or(|b| b > ch)
        {
            return Err("present scaled image outside its canvas");
        }
    }
    if !t.extra.is_empty() && (t.staged || t.scaled.is_some()) {
        return Err("present pieces with a staged or scaled copy");
    }
    if t.extra.len() > MAX_PIECES {
        return Err("present: too many pieces");
    }
    check_rect(t, (iw, ih), t.src, t.offset, swap_rb)?;
    for &(r, offset) in &t.extra {
        check_rect(t, (iw, ih), r, offset, swap_rb)?;
    }
    Ok(())
}

/// Most rectangles one Present copies besides its first ([`GpuTarget::with_pieces`]).
pub const MAX_PIECES: usize = 32;

/// `check_copy` of one rectangle `(x, y, w, h)` of an `iw` x `ih` image copied to `offset`.
fn check_rect(
    t: &GpuTarget,
    (iw, ih): (u32, u32),
    (x, y, w, h): (u32, u32, u32, u32),
    offset: usize,
    swap_rb: bool,
) -> Result<(), &'static str> {
    if w == 0
        || h == 0
        || x.checked_add(w).is_none_or(|r| r > iw)
        || y.checked_add(h).is_none_or(|b| b > ih)
    {
        return Err("present source rectangle outside the texture");
    }
    let row = w as usize * 4;
    let end = (h as usize - 1)
        .checked_mul(t.bytes_per_row)
        .and_then(|v| v.checked_add(row))
        .and_then(|v| v.checked_add(offset));
    if t.bytes_per_row < row || end.is_none_or(|e| e > t.len) {
        return Err("present destination outside the target memory");
    }
    // The swap kernel addresses whole 32-bit words.
    if swap_rb && !(offset.is_multiple_of(4) && t.bytes_per_row.is_multiple_of(4)) {
        return Err("present destination not 4-byte aligned");
    }
    Ok(())
}

/// The 8-bit format an image of `format` is drawn into before its copy into a BGRX frame
/// (gfx-v3): None for the 4-byte 8-bit formats, copied as they are (RGBA with the swap
/// kernel). The 10-bit ones are quantised to 8 bits (`Bgra8Unorm`). RGBA16F with `linear`
/// holds linear light, encoded to sRGB on the way (`Bgra8UnormSrgb`: scRGB, as DXGI and DWM
/// read FP16 swap chains and Vulkan's `VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT`; the D3D
/// layer overlay assumes the same); without, it holds sRGB-encoded values (Vulkan's
/// `VK_COLOR_SPACE_SRGB_NONLINEAR_KHR`), quantised as they are (`Bgra8Unorm`). The formats
/// are those `Texture::retain_2d` takes ([`vmmate_metal::PRESENTABLE_FORMATS`]); anything
/// else cannot be shown: an error.
pub fn frame_conversion(
    format: vmmate_metal::PixelFormat,
    linear: bool,
) -> Result<Option<vmmate_metal::PixelFormat>, &'static str> {
    use vmmate_metal::PixelFormat as P;
    match format {
        P::Bgra8Unorm | P::Bgra8UnormSrgb | P::Rgba8Unorm | P::Rgba8UnormSrgb => Ok(None),
        P::Rgb10a2Unorm | P::Bgr10a2Unorm => Ok(Some(P::Bgra8Unorm)),
        P::Rgba16Float if linear => Ok(Some(P::Bgra8UnormSrgb)),
        P::Rgba16Float => Ok(Some(P::Bgra8Unorm)),
        _ => Err("present: an image format the frame cannot show"),
    }
}

/// HDR1: whether a Present of an image of `format` (`plain`: single-sampled 2D) for a window
/// whose output is `hdr` goes into the window's layer as it is, in EDR: PQ in RGB10A2 or scRGB
/// in RGBA16F, to a layer target (`layer`) whose feed has not refused HDR. Everything else is
/// today's path (an SDR window always is).
pub(crate) fn hdr_passthrough(
    format: vmmate_metal::PixelFormat,
    plain: bool,
    hdr: vmmate_gpucmd::hdr::Output,
    layer: bool,
) -> bool {
    use vmmate_gpucmd::hdr::Space;
    use vmmate_metal::PixelFormat as P;
    plain
        && layer
        && match hdr.space {
            Space::Sdr => false,
            Space::Pq => format == P::Rgb10a2Unorm,
            Space::ScRgb => format == P::Rgba16Float,
        }
}

/// HDR1: whether a PQ image that is not shown in EDR is mapped to SDR on its way into the
/// 8-bit image (instead of showing its codes as display values).
pub(crate) fn pq_to_sdr(
    format: vmmate_metal::PixelFormat,
    hdr: vmmate_gpucmd::hdr::Output,
) -> bool {
    hdr.space == vmmate_gpucmd::hdr::Space::Pq && format == vmmate_metal::PixelFormat::Rgb10a2Unorm
}

/// A gated copy encoded into a command buffer (not yet committed).
struct Encoded {
    event: Arc<SharedEvent>,
    reached: u64,
    go: u64,
    buf: Arc<Buffer>,
    copied: Result<(), String>,
    staged: Option<StagedCopy>,
}

/// Encodes the gated copy of `t.src` of `src` into `t`'s memory (checked by
/// `check_copy`), plus the red/blue swap when `swap_rb`; `linear`: a float `src` holds
/// linear light ([`frame_conversion`]).
fn encode_gated_copy(
    device: &vmmate_metal::Device,
    targets: &mut TargetBuffers,
    presenter: &mut Option<Presenter>,
    cb: &mut vmmate_metal::CommandBuffer,
    (src, t): (&vmmate_metal::Texture, &GpuTarget),
    (swap_rb, linear): (bool, bool),
) -> Result<Encoded, String> {
    let (w, h) = (t.src.2 as usize, t.src.3 as usize);
    let buf = if t.staged {
        targets.staging(device, w * 4 * h)?
    } else {
        targets.get(device, t)?
    };
    let (offset, bytes_per_row) = if t.staged {
        (0, w * 4)
    } else {
        (t.offset, t.bytes_per_row)
    };
    if presenter.is_none() {
        *presenter = Some(Presenter::new(device)?);
    }
    let Some(presenter) = presenter.as_mut() else {
        return Err("no presenter".into());
    };
    // An image of another format than the frame's 4-byte pixels (10-bit, half float) is
    // drawn into an 8-bit one first, which also puts its channels in BGRA order.
    let convert = frame_conversion(src.format(), linear)?;
    // A scaled or converted Present: the texture drawn to the scaled size and the frame's
    // pixel size first (before the gate: only the copy into the destination needs the
    // reader locked out).
    let full = (src.width(), src.height());
    let scaled = t.scaled.unwrap_or(Scaled {
        canvas: full,
        image: (0, 0, full.0, full.1),
    });
    let (canvas, bars) = (scaled.canvas, scaled.bars());
    let image_size = (scaled.image.2, scaled.image.3);
    // MetalFX spatial instead of the filter for a Present scaled up (a display mode below the
    // screen, a swap chain smaller than its window; `VMMATE_UPSCALE`): same format in and
    // out, so a conversion still draws
    let up = image_size.0 > src.width() && image_size.1 > src.height();
    if up {
        crate::interp::count_upscaled();
    }
    let profile = vmmate_upscale::profile::Profile::current();
    let spatial = convert.is_none() && up && profile.mode.spatial_present();
    // `VMMATE_PERFMODE_SCALER=fused`: no image before the gate; one kernel inside it filters
    // the app's texture into the visible rectangle of the destination (docs/designs/perfmode.md
    // section 2b)
    let fused = if spatial
        && profile.fused
        && offset.is_multiple_of(4)
        && bytes_per_row.is_multiple_of(4)
    {
        match presenter.fused_kernel(device) {
            Ok(k) => Some(k),
            Err(e) => {
                static LOGGED: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    eprintln!("vmmate-gpu: fused present scaler off: {e}");
                }
                None
            }
        }
    } else {
        None
    };
    let swap = if swap_rb && convert.is_none() && fused.is_none() {
        Some(presenter.swap_kernel(device)?)
    } else {
        None
    };
    let draw_into = match convert {
        _ if fused.is_some() => None,
        Some(f) => Some(f),
        None if canvas != full || bars => Some(src.format()),
        None => None,
    };
    let fx_image = if spatial && fused.is_none() {
        presenter.fx_scale(device, cb, src, image_size)
    } else {
        None
    };
    let scaled_image = match (draw_into, fx_image) {
        // MetalFX's image is the whole canvas: copied as it is
        (_, Some(fx)) if !bars => Some(fx),
        (Some(format), fx) => {
            // MetalFX's image is placed 1:1; else the texture is filtered to the image size
            let input = fx.as_deref().unwrap_or(src);
            let filter = if fx.is_some() {
                PresentFilter::Nearest
            } else {
                PresentFilter::current().resolve(full, image_size)
            };
            let (image, pipeline) = presenter.scale_target(device, format, filter, canvas)?;
            let colors = [Some(vmmate_metal::ColorTarget {
                texture: &image,
                load: if bars {
                    vmmate_metal::Load::Clear([0.0, 0.0, 0.0, 1.0])
                } else {
                    vmmate_metal::Load::DontCare
                },
                layers: vmmate_metal::Layers::SINGLE,
            })];
            let enc = cb.render_pass(&vmmate_metal::RenderPass::colors(&colors));
            let (x, y, w, h) = scaled.image;
            enc.set_viewport(x as f32, y as f32, w as f32, h as f32, 0.0, 1.0);
            enc.set_pipeline(&pipeline);
            enc.set_fragment_texture(0, input);
            enc.draw(vmmate_metal::Primitive::Triangle, 0, 3, 1, 0);
            Some(image)
        }
        (None, None) => None,
        // (None, Some(fx)) with bars: draw_into is Some whenever there are bars
        (None, Some(fx)) => Some(fx),
    };
    let image = scaled_image.as_deref().unwrap_or(src);
    let (event, reached, go) = presenter.next_gate();
    cb.encode_signal(&event, reached);
    // Held on the CPU (bounded): a gate nobody opens drops the copy and ends the buffer with an
    // error instead of blocking the queue.
    let _ = cb.encode_wait_timeout(&event, go, GATE_TIMEOUT_S);
    // `swap_rb` needs no pass with the fused kernel: it reads channels by name and always packs
    // BGRA, which is what the frame holds for RGBA and BGRA swap chains alike.
    let mut copied = match &fused {
        Some(k) => encode_scale_into(
            cb,
            k,
            src,
            &buf,
            offset,
            bytes_per_row,
            t.src,
            scaled.image,
            PresentFilter::current().resolve(full, image_size),
        ),
        None => cb
            .blit()
            .copy_texture_to_buffer(image, 0, 0, t.src, &buf, offset, bytes_per_row),
    };
    if let (Some(k), Ok(())) = (&swap, &copied) {
        let size = (t.src.2, t.src.3);
        copied = encode_swap_rb(cb, k, &buf, offset, bytes_per_row, size);
    }
    // The other visible parts (never staged: `check_copy`), inside the same gate.
    for &(r, off) in &t.extra {
        if copied.is_err() {
            break;
        }
        copied = cb
            .blit()
            .copy_texture_to_buffer(image, 0, 0, r, &buf, off, bytes_per_row);
        if let (Some(k), Ok(())) = (&swap, &copied) {
            copied = encode_swap_rb(cb, k, &buf, off, bytes_per_row, (r.2, r.3));
        }
    }
    let staged = t.staged.then(|| StagedCopy {
        buf: buf.clone(),
        row: w * 4,
        rows: h,
        // SAFETY: inside the target memory (`check_copy`).
        dst: unsafe { t.base.add(t.offset) },
        dst_stride: t.bytes_per_row,
    });
    Ok(Encoded {
        event,
        reached,
        go,
        buf,
        copied,
        staged,
    })
}

/// Draws a texture 1:1 into a layer's drawable (one full-viewport triangle; the pixel's
/// texel by integer read, clamped to the texture). Writing logical RGBA into the BGRA
/// drawable reorders channels; an sRGB source is drawn into an sRGB drawable so the bytes
/// stay what the app stored.
const LAYER_MSL: &str = "#include <metal_stdlib>
using namespace metal;
struct V { float4 pos [[position]]; };
vertex V layer_vs(uint id [[vertex_id]]) {
    float2 p = float2((id << 1) & 2, id & 2);
    V v;
    v.pos = float4(p * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    return v;
}
fragment float4 layer_fs(V in [[stage_in]], texture2d<float> src [[texture(0)]]) {
    uint2 last = uint2(src.get_width() - 1, src.get_height() - 1);
    return src.read(min(uint2(in.pos.xy), last));
}
fragment float4 layer_fs_flip(V in [[stage_in]], texture2d<float> src [[texture(0)]]) {
    uint2 last = uint2(src.get_width() - 1, src.get_height() - 1);
    uint2 p = min(uint2(in.pos.xy), last);
    return src.read(uint2(p.x, last.y - p.y));
}
";

/// FSR1's robust contrast-adaptive sharpening (RCAS, AMD FidelityFX FSR1, MIT; the lobe formula
/// of `FsrRcasF`): `c` sharpened against its four neighbours with weight `sharp` (2^-stops; 0
/// returns `c`). The lobe is limited as FSR's (FSR_RCAS_LIMIT), and the result is clamped to the
/// five pixels' range, so an edge steepens without a halo past either side (measured: unclamped,
/// a 64|192 edge scaled 1.5x rang to 55 and 201). Values are
/// perceptual (gamma-encoded): callers holding linear light pass square roots and square the
/// result (FSR's own advice for linear input).
const RCAS_MSL: &str = "
static float3 rcas(float3 c, float3 n, float3 s, float3 e, float3 w, float sharp) {
    if (sharp <= 0.0) return c;
    float3 mn4 = min(min(n, s), min(e, w));
    float3 mx4 = max(max(n, s), max(e, w));
    float3 hit_min = min(mn4, c) / max(4.0 * max(mx4, c), 1.0e-5);
    float3 hit_max = (1.0 - max(mx4, c)) / min(4.0 * mn4 - 4.0, -1.0e-5);
    float3 l = max(-hit_min, hit_max);
    float lobe = max(-0.1875, min(max(l.r, max(l.g, l.b)), 0.0)) * sharp;
    float3 o = (lobe * (n + s + e + w) + c) / (4.0 * lobe + 1.0);
    return clamp(o, min(mn4, c), max(mx4, c));
}
";

/// The hosted layer route's draw with RCAS (performance mode, `Profile::sharpen_layer`;
/// docs/designs/perfmode.md PM3): the image 1:1 as [`LAYER_MSL`] draws it, each pixel sharpened
/// against its four neighbours at the render size, before Core Animation stretches the layer to
/// its bounds. `SHARP` and `SRGB` are prepended per pipeline.
const LAYER_RCAS_MSL: &str = "
static float4 rcas_at(texture2d<float> src, uint2 p, bool flip) {
    uint2 last = uint2(src.get_width() - 1, src.get_height() - 1);
    p = min(p, last);
    if (flip) p.y = last.y - p.y;
    float4 c = src.read(p);
    float3 n = src.read(uint2(p.x, p.y > 0 ? p.y - 1 : 0)).rgb;
    float3 s = src.read(uint2(p.x, min(p.y + 1, last.y))).rgb;
    float3 w = src.read(uint2(p.x > 0 ? p.x - 1 : 0, p.y)).rgb;
    float3 e = src.read(uint2(min(p.x + 1, last.x), p.y)).rgb;
    if (SRGB) {
        float3 o = rcas(sqrt(c.rgb), sqrt(n), sqrt(s), sqrt(e), sqrt(w), SHARP);
        return float4(o * o, c.a);
    }
    return float4(rcas(c.rgb, n, s, e, w, SHARP), c.a);
}
fragment float4 layer_fs_rcas(V in [[stage_in]], texture2d<float> src [[texture(0)]]) {
    return rcas_at(src, uint2(in.pos.xy), false);
}
fragment float4 layer_fs_flip_rcas(V in [[stage_in]], texture2d<float> src [[texture(0)]]) {
    return rcas_at(src, uint2(in.pos.xy), true);
}
";

/// The layer present's pipelines by drawable format (BGRA8Unorm and BGRA8Unorm_sRGB; with
/// HDR1, BGR10A2Unorm and RGBA16Float), each drawing the image as it is or upside down (an
/// external OpenGL image, `feed::post_external`), and for the 8-bit formats optionally with
/// RCAS sharpening ([`LAYER_RCAS_MSL`]).
#[derive(Default)]
pub(crate) struct LayerPipelines {
    pipelines: Vec<(
        (vmmate_metal::PixelFormat, bool, bool),
        Option<vmmate_metal::RenderPipeline>,
    )>,
}

/// The RCAS weight the hosted layer route draws with for `format` (0: none): performance mode
/// renders scaled with the fused scaler (`Profile::sharpen_layer`), the format is 8-bit SDR and
/// the present filter is not nearest (pixel art and integer scales stay unsharpened).
pub(crate) fn layer_sharpness(format: vmmate_metal::PixelFormat) -> f32 {
    use vmmate_metal::PixelFormat as P;
    let p = vmmate_upscale::profile::Profile::current();
    let eight_bit = matches!(format, P::Bgra8Unorm | P::Bgra8UnormSrgb);
    if !p.sharpen_layer || !eight_bit || PresentFilter::current() == PresentFilter::Nearest {
        return 0.0;
    }
    p.sharpness()
}

impl LayerPipelines {
    /// The pipeline drawing into `format` (upside down when `flip`), sharpened with weight
    /// `sharp` (> 0, a process-wide constant: [`layer_sharpness`]) when the format is 8-bit.
    pub(crate) fn get(
        &mut self,
        device: &vmmate_metal::Device,
        format: vmmate_metal::PixelFormat,
        flip: bool,
        sharp: f32,
    ) -> Result<&vmmate_metal::RenderPipeline, String> {
        use vmmate_metal::PixelFormat as P;
        let srgb = format == P::Bgra8UnormSrgb;
        let sharpen = sharp > 0.0 && matches!(format, P::Bgra8Unorm | P::Bgra8UnormSrgb);
        let key = (format, flip, sharpen);
        let at = match self.pipelines.iter().position(|(k, _)| *k == key) {
            Some(i) => i,
            None => {
                self.pipelines.push((key, None));
                self.pipelines.len() - 1
            }
        };
        let slot = &mut self.pipelines[at].1;
        if slot.is_none() {
            let lib = if sharpen {
                device.compile(&format!(
                    "{LAYER_MSL}constant float SHARP = {sharp:?};\nconstant bool SRGB = {srgb};\n{RCAS_MSL}{LAYER_RCAS_MSL}"
                ))?
            } else {
                device.compile(LAYER_MSL)?
            };
            let fs = match (flip, sharpen) {
                (false, false) => "layer_fs",
                (true, false) => "layer_fs_flip",
                (false, true) => "layer_fs_rcas",
                (true, true) => "layer_fs_flip_rcas",
            };
            let (vs, fs) = (lib.function("layer_vs")?, lib.function(fs)?);
            *slot = Some(device.new_render_pipeline(&vmmate_metal::PipelineDesc {
                vertex: &vs,
                fragment: Some(&fs),
                colors: &[Some(format)],
                depth: None,
                blend: &[],
                alpha_to_coverage: false,
                samples: 1,
                input_primitive: None,
                attributes: &[],
                layouts: &[],
            })?);
        }
        slot.as_ref().ok_or_else(|| "layer pipeline".to_string())
    }
}

/// Presents of images another Metal user rendered on its own command queue into window
/// layers (vmmate's Vulkan on display "desktop": MoltenVK renders into headless swapchain
/// images). MoltenVK's own `CAMetalLayer` swapchain takes a drawable
/// inside the app's `vkQueueSubmit`, where `nextDrawable` blocks at the compositor's pace
/// (twice per 60 Hz refresh: every Vulkan app at 120 FPS, as for Direct3D).
/// Here the copy into a slot of the layer's feed ([`crate::feed`]) is committed on the
/// app's own queue, after the frame and before anything the app renders into the image
/// next, and the feed's thread draws it once complete: the app never waits for a drawable.
///
/// Ordering: MoltenVK (synchronous queue submits, its default; win32u's patch checks it)
/// encodes the present's semaphore waits into a command buffer of the present queue's
/// `MTLCommandQueue` and commits it before `vkQueuePresentKHR` returns, so the copy,
/// committed after it on that queue, runs after the waits, whichever queue rendered the
/// image (`external_copy_waits_for_another_queues_render` checks that ordering).
pub struct ExternalLayerPresenter {
    issued: u64,
    /// Copies not known to be complete, oldest first: (number, completion).
    pending: std::collections::VecDeque<(u64, vmmate_metal::Completion)>,
}

impl ExternalLayerPresenter {
    /// A presenter for images of `_device` (the feeds are the display core's, opened when
    /// a window's layer is registered).
    pub fn new(_device: vmmate_metal::Device) -> ExternalLayerPresenter {
        ExternalLayerPresenter {
            issued: 0,
            pending: std::collections::VecDeque::new(),
        }
    }

    /// Presents `src` into `layer`: its copy goes on `queue` (the queue the image was
    /// presented on, after its work). Returns the copy's number for [`Self::wait`] (`src`
    /// may be written again once it completed) and, for `sync_interval` > 0, the wait for
    /// the feed to take the previous image: to be done after releasing this presenter.
    ///
    /// # Safety
    /// `queue` is a live `MTLCommandQueue` of this presenter's device.
    pub unsafe fn present(
        &mut self,
        queue: vmmate_metal::Id,
        src: &vmmate_metal::Texture,
        layer: &Arc<vmmate_metal::MetalLayer>,
        sync_interval: u32,
    ) -> Result<(u64, crate::feed::FeedWait), String> {
        let feed = crate::feed::layer_feed(layer)?;
        // SAFETY: the caller's contract.
        unsafe { self.present_feed(queue, src, &feed, sync_interval) }
    }

    /// Presents `src` through `feed` (a layer's, or a window frame's feed,
    /// [`crate::LayerFeed::frame`]), as [`Self::present`] does for a layer.
    ///
    /// # Safety
    /// `queue` is a live `MTLCommandQueue` of this presenter's device.
    pub unsafe fn present_feed(
        &mut self,
        queue: vmmate_metal::Id,
        src: &vmmate_metal::Texture,
        feed: &Arc<crate::LayerFeed>,
        sync_interval: u32,
    ) -> Result<(u64, crate::feed::FeedWait), String> {
        let w = feed.begin(src.format(), src.width(), src.height())?;
        // SAFETY: the caller's contract.
        unsafe { self.present_write(queue, src, feed, w, sync_interval) }
    }

    /// [`Self::present_feed`] through a presenter shared by the process's windows: the
    /// feed's slot is taken first, without `presenter`'s lock ([`crate::LayerFeed::begin`]
    /// waits up to seconds for a busy slot's copy and draw; no other window's present may
    /// wait behind that, gfx-v3), then the copy is encoded and committed under the lock.
    /// `linear`: a float image holds linear light ([`crate::feed::FeedWrite::set_linear`]).
    ///
    /// # Safety
    /// `queue` is a live `MTLCommandQueue` of this presenter's device.
    pub unsafe fn present_shared(
        presenter: &std::sync::Mutex<ExternalLayerPresenter>,
        queue: vmmate_metal::Id,
        src: &vmmate_metal::Texture,
        feed: &Arc<crate::LayerFeed>,
        sync_interval: u32,
        linear: bool,
    ) -> Result<(u64, crate::feed::FeedWait), String> {
        let mut w = feed.begin(src.format(), src.width(), src.height())?;
        w.set_linear(linear);
        let mut p = presenter
            .lock()
            .map_err(|_| "Vulkan presenter poisoned".to_string())?;
        // SAFETY: the caller's contract.
        unsafe { p.present_write(queue, src, feed, w, sync_interval) }
    }

    /// Copies `src` on `queue` into the slot `w` of `feed` took, commits and posts it.
    ///
    /// # Safety
    /// `queue` is a live `MTLCommandQueue` of this presenter's device.
    unsafe fn present_write(
        &mut self,
        queue: vmmate_metal::Id,
        src: &vmmate_metal::Texture,
        feed: &Arc<crate::LayerFeed>,
        w: crate::feed::FeedWrite,
        sync_interval: u32,
    ) -> Result<(u64, crate::feed::FeedWait), String> {
        // SAFETY: the caller's contract (one reference for this present).
        let q = unsafe { vmmate_metal::Queue::retain(queue) }.ok_or("no queue")?;
        let mut cb = q.command_buffer();
        let b = ((0, 0, 0), (src.width(), src.height(), 1));
        cb.blit()
            .copy_texture(src, (0, 0), b, w.texture(), (0, 0), (0, 0, 0))?;
        w.signal_in(&mut cb);
        cb.commit();
        let completion = cb.completion()?;
        let (_, wait) = crate::feed::post(feed, w, sync_interval);
        self.issued += 1;
        // the deque stays short: completed copies at its front are dropped here
        while self
            .pending
            .front()
            .is_some_and(|(_, c)| c.poll().is_some())
        {
            self.pending.pop_front();
        }
        self.pending.push_back((self.issued, completion));
        Ok((self.issued, wait))
    }

    /// The completions of copy `n` and the unfinished ones before it, to wait on without
    /// holding this presenter (other windows' presents go on meanwhile).
    pub fn pending_upto(&self, n: u64) -> Vec<vmmate_metal::Completion> {
        self.pending
            .iter()
            .take_while(|(m, _)| *m <= n)
            .map(|(_, c)| c.retained())
            .collect()
    }

    /// Waits (at most `timeout` each) until copy `n` and those before it completed;
    /// whether they did.
    pub fn wait(&mut self, n: u64, timeout: Duration) -> bool {
        while let Some((m, c)) = self.pending.front() {
            if *m > n {
                break;
            }
            if c.wait_for(timeout).is_none() {
                return false;
            }
            self.pending.pop_front();
        }
        true
    }
}

impl crate::Executor {
    /// Presents `src` into `layer` through the layer's feed ([`crate::feed`]): copies it
    /// into a feed slot in this frame's command buffer, commits, and posts it. Never waits
    /// for the GPU or a drawable; `sync_interval` > 0 waits (bounded) until the feed took
    /// the previous image, and the layer then presents at the display's refresh.
    pub(crate) fn present_layer(
        &mut self,
        op: u16,
        src: &vmmate_metal::Texture,
        layer: &Arc<vmmate_metal::MetalLayer>,
        sync_interval: u32,
        overlay: Option<Overlay>,
        hdr: vmmate_gpucmd::hdr::Output,
    ) -> Result<(), crate::ExecError> {
        let feed =
            crate::feed::layer_feed(layer).map_err(|msg| crate::ExecError::Metal { op, msg })?;
        self.present_feed_target(op, src, &feed, sync_interval, overlay, hdr, None)
    }

    /// [`Self::present_layer`] into `feed` (a layer's, or a window's frame feed:
    /// [`crate::Target::Feed`]). `depth`: the frame's depth target (performance mode interp),
    /// copied into the slot with the image when it is single-sampled and of the
    /// image's size.
    #[allow(
        clippy::too_many_arguments,
        reason = "the Present's command, image, feed, interval, HUD, HDR output and depth are separate inputs"
    )]
    pub(crate) fn present_feed_target(
        &mut self,
        op: u16,
        src: &vmmate_metal::Texture,
        feed: &Arc<crate::LayerFeed>,
        sync_interval: u32,
        overlay: Option<Overlay>,
        hdr: vmmate_gpucmd::hdr::Output,
        depth: Option<vmmate_upscale::profile::fg::DepthChoice>,
    ) -> Result<(), crate::ExecError> {
        let metal = |msg| crate::ExecError::Metal { op, msg };
        let depth = depth
            .and_then(|c| {
                self.target(op, c.id, vmmate_gpucmd::cmd::ViewKind::DepthStencil)
                    .ok()
                    .map(|(t, _)| (t, c.reversed))
            })
            .filter(|(t, _)| {
                t.samples() == 1 && (t.width(), t.height()) == (src.width(), src.height())
            });
        let mut w = feed
            .begin(src.format(), src.width(), src.height())
            .map_err(metal)?;
        w.set_hdr(hdr);
        let depth = depth.and_then(|(t, r)| w.depth_target(t.format(), r).ok().map(|d| (t, d)));
        let slot = w.texture().clone();
        let b = ((0, 0, 0), (src.width(), src.height(), 1));
        if overlay.is_none() && !feed.copies_in_order() {
            // The frame's batch first (its event value is what the copy waits for), then
            // the copy on the copy queue: a fence the app signals after this Present
            // completes with the frame, one copy (2 x 4 bytes a pixel of memory traffic,
            // ~50-70 us at 1280x720 on M2) earlier.
            self.note_break(crate::tbdr::BreakCause::Present);
            self.commit();
            let after = self.serial;
            let device = self.device.clone();
            if let Some(mut cb) = self.copies.copy_buffer(&device, &self.event, after) {
                let blit = cb.blit();
                let copied = blit.copy_texture(src, (0, 0), b, &slot, (0, 0), (0, 0, 0));
                if let Some((d, slot_d)) = &depth {
                    let _ = blit.copy_texture(d, (0, 0), b, slot_d, (0, 0), (0, 0, 0));
                }
                w.signal_in(&mut cb);
                self.copies.done_in(&mut cb);
                cb.commit();
                copied.map_err(metal)?;
                self.stats.layer_copies_queued += 1;
                let (_, wait) = crate::feed::post(feed, w, sync_interval);
                wait.wait();
                return Ok(());
            }
        }
        self.note_break(crate::tbdr::BreakCause::Present);
        let blit = self.command_buffer().blit();
        blit.copy_texture(src, (0, 0), b, &slot, (0, 0), (0, 0, 0))
            .map_err(metal)?;
        if let Some((d, slot_d)) = &depth {
            let _ = blit.copy_texture(d, (0, 0), b, slot_d, (0, 0), (0, 0, 0));
        }
        // The HUD over the copy (the app's back buffer is never touched): a staging buffer
        // blitted into the slot after the image, in the same command buffer.
        if let Some(o) = overlay
            && let Some(bytes) = overlay_bytes_hdr(&o, slot.format(), hdr.space)
            && let Some((x, y, w, h)) = overlay_box(&o, slot.width(), slot.height())
        {
            self.retire();
            self.pool.collect(self.release_serial());
            let staging = self.pool.with_bytes(&self.device, &bytes).map_err(metal)?;
            let row = bytes.len() / o.height as usize;
            self.command_buffer()
                .blit()
                .copy_buffer_to_box(
                    &staging,
                    0,
                    (row, row * h as usize),
                    &slot,
                    0,
                    0,
                    ((x, y, 0), (w, h, 1)),
                )
                .map_err(metal)?;
            self.pool.retire_raw(self.encoding_serial(), staging);
        }
        w.signal_in(self.command_buffer());
        // Committed before it is posted: the feed draws it once the copy completed.
        self.commit();
        let (_, wait) = crate::feed::post(feed, w, sync_interval);
        // The executor is this swap chain's own: nothing else waits behind it.
        wait.wait();
        Ok(())
    }

    /// [`ZeroCopy`]: shows texture `id` (`tex`, the id's own texture) in `feed` without a copy.
    /// Ok(false): this Present takes the copy instead (not a flip swap chain, a view, a
    /// converted image, a reserved or layered texture, every external slot in use).
    pub(crate) fn present_layer_zero_copy(
        &mut self,
        op: u16,
        id: u32,
        tex: &Arc<vmmate_metal::Texture>,
        feed: &Arc<crate::LayerFeed>,
        sync_interval: u32,
        flip: u32,
    ) -> Result<bool, crate::ExecError> {
        use crate::feed::ExternalUse;
        use vmmate_gpucmd::cmd::present_flags as pf;
        let rename = match flip {
            pf::FLIP_RENAME => true,
            pf::FLIP_DISCARD_BLT if self.layer_zc.mode() >= 2 => true,
            pf::FLIP_DISTINCT => false,
            _ => return Ok(false),
        };
        let dxgi_format = match self.objects.get(&id) {
            Some(crate::Object::Texture(t, f)) if Arc::ptr_eq(t, tex) => *f,
            _ => return Ok(false),
        };
        if tex.is_sparse() || tex.levels() != 1 || tex.slices() != 1 {
            return Ok(false);
        }
        let device = self.device.clone();
        // a ring of another feed or model, or one the id's texture left (upgrade_texture): anew
        if self.layer_zc.rings.get(&id).is_some_and(|r| {
            !Arc::ptr_eq(&r.feed, feed) || r.rename != rename || !Arc::ptr_eq(&r.texs[r.cur], tex)
        }) {
            self.layer_zc.forget(id);
        }
        if !self.layer_zc.rings.contains_key(&id) {
            if crate::shader::profiling() {
                eprintln!(
                    "vmmate-gpu: texture {id} ({}x{}, buffer model {flip}) presents without a copy ({})",
                    tex.width(),
                    tex.height(),
                    if rename { "renamed" } else { "distinct" }
                );
            }
            let views = if rename {
                self.views_of(tex)
            } else {
                Vec::new()
            };
            self.layer_zc.rings.insert(
                id,
                Ring {
                    feed: feed.clone(),
                    texs: vec![tex.clone()],
                    cur: 0,
                    rename,
                    views,
                    made: HashMap::new(),
                },
            );
        }
        // In the frame's own buffer when the feed has a spare drawable for it: no post, no rename
        // (the app's next writes follow the draw on this queue)
        let format = crate::feed::in_cb_format(tex);
        let sharp = self.incb_sharpness(format);
        if self.layer_incb.forced.unwrap_or_else(incb_on)
            && self.lanes_hoist_ok()
            && self
                .layer_incb
                .pipelines
                .get(&device, format, false, sharp)
                .is_ok()
        {
            if let Some(take) = feed.take_spare(tex) {
                if let Err(take) = self.try_present_layer_mtl4(id, tex, feed, take, sharp) {
                    self.present_layer_in_cb(tex, feed, take);
                }
                return Ok(true);
            }
            self.stats.layer_incb_misses += 1;
        }
        // A renamed buffer's next texture: one of its ring the feed holds no posted image of
        // (idle first, else the one whose draw is waited for), or a new one while the ring is
        // short. Chosen before the post, which only frees images.
        let next = match self.layer_zc.rings.get_mut(&id) {
            Some(r) if r.rename => {
                let mut pick = None;
                for (i, t) in r.texs.iter().enumerate().filter(|&(i, _)| i != r.cur) {
                    match feed.external_use(t) {
                        ExternalUse::Idle => {
                            pick = Some((i, true));
                            break;
                        }
                        ExternalUse::Drawing(..) if pick.is_none() => pick = Some((i, false)),
                        _ => {}
                    }
                }
                if !matches!(pick, Some((_, true)))
                    && r.texs.len() < RING
                    && let Ok(t) = device.new_texture(&tex.desc())
                {
                    r.texs.push(Arc::new(t));
                    pick = Some((r.texs.len() - 1, true));
                }
                match pick {
                    Some((i, _)) => Some(i),
                    None => return Ok(false),
                }
            }
            _ => None,
        };
        // the frame's batch first: the feed draws `tex` once the batch's event reached it
        self.note_break(crate::tbdr::BreakCause::Present);
        self.commit();
        let after = self.serial;
        let Ok((_, wait)) =
            crate::feed::post_external_after(feed, tex, sync_interval, (&self.event, after))
        else {
            return Ok(false);
        };
        if let Some(i) = next
            && let Some(r) = self.layer_zc.rings.get_mut(&id)
        {
            let new = r.texs[i].clone();
            let (mut views, mut made) = (std::mem::take(&mut r.views), std::mem::take(&mut r.made));
            let index = crate::views::ViewIndex {
                ids: &mut views,
                made: &mut made,
                to: i,
            };
            let swapped = self.swap_texture(op, id, tex, &new, dxgi_format, Some(index));
            if let Some(r) = self.layer_zc.rings.get_mut(&id) {
                (r.views, r.made) = (views, made);
                if swapped.is_ok() {
                    r.cur = i;
                }
            }
            swapped?;
        }
        self.zc_waits(feed, Some(tex));
        self.stats.layer_zero_copies += 1;
        wait.wait();
        Ok(true)
    }

    /// The in-CB draw's RCAS weight for `format`: the feed thread's ([`layer_sharpness`], so
    /// performance mode sharpens in-CB presents as it does the feed's draws), one value for the
    /// pre-build and the draw, whose pipeline keys must match.
    fn incb_sharpness(&self, format: vmmate_metal::PixelFormat) -> f32 {
        self.layer_incb
            .sharp
            .unwrap_or_else(|| layer_sharpness(format))
    }

    /// [`InCbPresents`]: draws `tex` into the spare drawable `take` as the last encoder of the
    /// frame's command buffer (after every writer of `tex` on this queue: hazard tracking orders
    /// them), presents it there and commits. Its pipeline was made before the take (nothing here
    /// fails once the drawable is taken). A vsync Present waits for nothing more: the image before
    /// it had a drawable when this one took the spare.
    fn present_layer_in_cb(
        &mut self,
        tex: &Arc<vmmate_metal::Texture>,
        feed: &Arc<crate::LayerFeed>,
        take: crate::feed::InCb,
    ) {
        let device = self.device.clone();
        let sharp = self.incb_sharpness(take.format);
        let mut pipelines = std::mem::take(&mut self.layer_incb.pipelines);
        self.note_break(crate::tbdr::BreakCause::Present);
        self.end_encoder();
        let mut drawn = false;
        let capture = 'enc: {
            let Ok(pipeline) = pipelines.get(&device, take.format, false, sharp) else {
                break 'enc None;
            };
            drawn = true;
            let target = take.drawable.texture(take.drawable.size(), take.format);
            let cb = self.command_buffer();
            let colors = [Some(vmmate_metal::ColorTarget {
                texture: &target,
                load: vmmate_metal::Load::DontCare,
                layers: vmmate_metal::Layers::SINGLE,
            })];
            let enc = cb.render_pass(&vmmate_metal::RenderPass::colors(&colors));
            enc.set_pipeline(pipeline);
            enc.set_fragment_texture(0, tex);
            enc.draw(vmmate_metal::Primitive::Triangle, 0, 3, 1, 0);
            let capture = take
                .capture
                .then(|| crate::feed::capture_into(&device, cb, pipeline, tex, take.format))
                .flatten();
            feed.in_cb_feedback(&take);
            cb.present_drawable(&take.drawable);
            #[cfg(test)]
            if self.test_capture_drawable {
                self.test_last_drawable =
                    Some(take.drawable.texture(take.drawable.size(), take.format));
            }
            capture
        };
        self.layer_incb.pipelines = pipelines;
        self.commit();
        if feed.flushes() {
            vmmate_metal::remote::flush_transactions();
        }
        feed.in_cb_committed(&take, tex, capture, (&self.event, self.serial));
        self.zc_waits(feed, Some(tex));
        // the pipeline was made before the take, so the draw cannot be skipped (row 456 N2)
        debug_assert!(drawn, "in-CB present without its pipeline");
        if !drawn {
            self.stats.layer_incb_misses += 1;
            return;
        }
        if !self.layer_incb.logged && crate::shader::profiling() {
            self.layer_incb.logged = true;
            eprintln!(
                "vmmate-gpu: texture {}x{} presents in the frame's command buffer (in-CB)",
                tex.width(),
                tex.height()
            );
        }
        self.stats.layer_incb_presents += 1;
        self.stats.layer_zero_copies += 1;
    }

    /// Before the app writes a back buffer shown in `feed` again: executor buffers wait for
    /// the feed's draw of it (the current texture of every ring of the feed but `posted`, the
    /// image just posted).
    pub(crate) fn zc_waits(
        &mut self,
        feed: &Arc<crate::LayerFeed>,
        posted: Option<&Arc<vmmate_metal::Texture>>,
    ) {
        use crate::feed::ExternalUse;
        let mut waits = Vec::new();
        for r in self
            .layer_zc
            .rings
            .values()
            .filter(|r| Arc::ptr_eq(&r.feed, feed))
        {
            let t = &r.texs[r.cur];
            if posted.is_some_and(|p| Arc::ptr_eq(p, t)) {
                continue;
            }
            match feed.external_use(t) {
                ExternalUse::Idle => {}
                ExternalUse::Drawing(e, v) => waits.push((t.clone(), Some((e, v)))),
                ExternalUse::Posted => waits.push((t.clone(), None)),
            }
        }
        let use_held_wait = !(self.n12_present_on_live()
            && self
                .n12_last_group()
                .is_some_and(|g| g != 0 && g == self.serial));
        for (t, draw) in waits {
            self.stats.layer_zero_copy_waits += 1;
            match draw {
                Some((e, v)) if use_held_wait => self.copies.wait_draw(e, v),
                _ => {
                    let _ = feed.wait_external_idle(&t, crate::feed::TAKE_WAIT);
                }
            }
        }
    }

    /// Encodes a gated copy of `src` into the target's memory, commits it and hands it to
    /// the presenter thread. Never waits for the GPU (except to throttle: more than
    /// [`MAX_QUEUED`] Presents outstanding).
    pub(crate) fn present_zero_copy(
        &mut self,
        op: u16,
        owner: u32,
        src: &vmmate_metal::Texture,
        t: GpuTarget,
        swap_rb: bool,
    ) -> Result<(), crate::ExecError> {
        let metal = |msg| crate::ExecError::Metal { op, msg };
        check_copy(src, &t, swap_rb).map_err(|what| crate::ExecError::BadValue { op, what })?;
        let device = self.device.clone();
        let hung = self.gpu_hung() || self.stopped.is_some();
        match self.frame_copies.route(&device, src, t.staged, hung) {
            copyq::Route::CopyQueue => {
                return self.present_copy_queue(op, owner, src, t, swap_rb);
            }
            copyq::Route::Fallback(why) => match why {
                copyq::Fallback::NoBoundedWait => {
                    vmmate_bstats::unix::add(vmmate_bstats::col::FQ_FB_NO_WAIT, 1);
                    self.stats.fq_fallback_no_bounded_wait += 1;
                }
                copyq::Fallback::Staged => {
                    vmmate_bstats::unix::add(vmmate_bstats::col::FQ_FB_STAGED, 1);
                    self.stats.fq_fallback_staged += 1;
                }
                copyq::Fallback::Hung => self.stats.fq_fallback_hung += 1,
            },
            copyq::Route::Off => {}
        }
        // The frame's own work goes in a command buffer of its own: a copy that fails
        // (the sink's memory cannot be made GPU-resident) must not take
        // the frame's rendering down with it.
        self.note_break(crate::tbdr::BreakCause::Present);
        self.commit();
        self.command_buffer();
        let (targets, presenter) = (&mut self.targets, &mut self.presenter);
        let Some(cb) = self.cb.as_mut() else {
            return Err(metal("present: no command buffer".into()));
        };
        self.frame_copies.wait_pending_in(cb);
        let e = encode_gated_copy(&device, targets, presenter, cb, (src, &t), (swap_rb, true))
            .map_err(metal)?;
        // last but for what commit() appends: the executor's own signal, with no work after the
        // copy, so the status follows the finish within microseconds
        if let (Some(p), Some(cb)) = (self.presenter.as_ref(), self.cb.as_mut()) {
            p.encode_finish(cb, e.reached);
        }
        self.commit();
        let completion = match self.inflight.back().map(|(cb, _)| cb.completion()) {
            Some(Ok(c)) => c,
            // Unreachable (just committed); never leave the GPU waiting on the gate.
            _ => {
                e.event.signal(e.go);
                return Err(metal("present: no committed command buffer".into()));
            }
        };
        let job = Job {
            reached: e.reached,
            gated: true,
            completion,
            publish: e.copied.is_ok().then_some(t.publish),
            keep: vec![t.keep, e.buf as KeepAlive],
            staged: e.staged,
            queued: None,
        };
        if let Some(p) = self.presenter.as_mut() {
            p.submit(job);
        }
        e.copied.map_err(metal)
    }

    /// [`Executor::present_zero_copy`] with the gated copy on the copy queue (FQ1): the
    /// presented rectangle is blitted into a snapshot at the end of the frame's batch, and the
    /// copy queue waits for that batch on the GPU, then runs the gated copy from the snapshot.
    /// The render queue never waits for the presenter thread.
    fn present_copy_queue(
        &mut self,
        op: u16,
        owner: u32,
        src: &vmmate_metal::Texture,
        t: GpuTarget,
        swap_rb: bool,
    ) -> Result<(), crate::ExecError> {
        let metal = |msg| crate::ExecError::Metal { op, msg };
        let device = self.device.clone();
        let fc = &mut self.frame_copies;
        let (Some(queue), Some(done), Some(ready)) =
            (fc.queue.as_ref(), fc.done.clone(), fc.ready.clone())
        else {
            return Err(metal("present: no copy queue".into()));
        };
        let number = fc.count + 1;
        let key = (src.width(), src.height(), src.format());
        let snap = fc
            .snapshots
            .get((key, owner), copyq::Slots::slot(number), number, || {
                device
                    .new_texture(&vmmate_metal::TextureDesc {
                        ty: vmmate_metal::TextureType::D2,
                        format: key.2,
                        width: key.0,
                        height: key.1,
                        depth: 1,
                        levels: 1,
                        slices: 1,
                        samples: 1,
                        usage: vmmate_metal::TextureUsage::SHADER_READ,
                        storage: vmmate_metal::StorageMode::Private,
                        cpu_optimized: false,
                    })
                    .map(Arc::new)
            })
            .map_err(metal)?;
        // The copy first: an encode error before its gate drops the buffer uncommitted, so the
        // number stays free and nothing reaches the render queue.
        let mut ccb = queue.command_buffer();
        let _ = ccb.encode_wait_timeout(&ready, number, GATE_TIMEOUT_S);
        let e = encode_gated_copy(
            &device,
            &mut self.targets,
            &mut self.presenter,
            &mut ccb,
            (&snap, &t),
            (swap_rb, true),
        )
        .map_err(metal)?;
        // from here on the copy commits whatever fails: copy numbers signal in order
        self.frame_copies.count = number;
        let (_, wait) = self
            .frame_copies
            .slots
            .acquire(number, done.signaled_value());
        // a scaled or converted Present draws the whole texture; else only what is copied;
        // nothing when the copy itself was not encoded
        let whole = t.scaled.is_some()
            || frame_conversion(src.format(), true)
                .ok()
                .flatten()
                .is_some();
        let rects: Vec<_> = std::iter::once(t.src)
            .chain(t.extra.iter().map(|&(r, _)| r))
            .collect();
        let snap_box = e
            .copied
            .is_ok()
            .then(|| copyq::snapshot_box((src.width(), src.height()), whole, &rects))
            .flatten();
        if snap_box.is_some() && wait.is_some() {
            self.stats.fq_render_waits += 1;
            vmmate_bstats::unix::add(vmmate_bstats::col::FQ_RENDER_WAITS, 1);
        }
        let mut snapped = Ok(());
        self.note_break(crate::tbdr::BreakCause::Present);
        let cb = self.command_buffer();
        if let Some((x, y, w, h)) = snap_box {
            if let Some(v) = wait {
                // never in practice: the Present throttle already waited for that copy
                let _ = cb.encode_wait_timeout(&done, v, GATE_TIMEOUT_S);
            }
            snapped = cb.blit().copy_texture(
                src,
                (0, 0),
                ((x, y, 0), (w, h, 1)),
                &snap,
                (0, 0),
                (x, y, 0),
            );
        }
        // the batch's last buffer: the copy waits for this; it comes for a failed batch too (rule 6)
        cb.encode_signal(&ready, number);
        self.commit();
        let frame = match self.inflight.back() {
            Some((cb, s)) if *s == self.serial => cb.completion().ok(),
            _ => None,
        };
        ccb.encode_signal(&done, number);
        if let Some(p) = self.presenter.as_ref() {
            p.encode_finish(&mut ccb, e.reached);
        }
        ccb.commit();
        let completion = match ccb.completion() {
            Ok(c) => c,
            // Unreachable (just committed); never leave the GPU waiting on the gate.
            Err(_) => {
                e.event.signal(e.go);
                return Err(metal("present: no committed command buffer".into()));
            }
        };
        self.stats.fq_copies += 1;
        vmmate_bstats::unix::add(vmmate_bstats::col::FQ_COPIES, 1);
        let job = Job {
            reached: e.reached,
            gated: true,
            completion,
            publish: e.copied.is_ok().then_some(t.publish),
            keep: vec![t.keep, e.buf as KeepAlive, snap as KeepAlive],
            staged: e.staged,
            queued: Some(Queued {
                frame,
                snapped: snapped.is_ok(),
            }),
        };
        if let Some(p) = self.presenter.as_mut() {
            p.submit(job);
        }
        e.copied.and(snapped).map_err(metal)
    }

    /// Zero-copy Presents published (or failed) so far.
    pub fn zero_copy_completed(&self) -> u64 {
        self.presenter.as_ref().map_or(0, Presenter::completed)
    }
}

/// Zero-copy presents of textures that something other than the executor rendered
/// (winemagic's OpenGL draws each frame into an IOSurface): the same gated GPU copy into
/// the sink's memory and the same presenter thread, on a queue of its own.
pub struct SurfacePresenter {
    device: vmmate_metal::Device,
    queue: Arc<vmmate_metal::Queue>,
    presenter: Option<Presenter>,
    targets: TargetBuffers,
    /// [`Self::present_layer_bytes`]'s staging buffers and their last copies.
    staging: Vec<(Buffer, Idle)>,
}

/// A staging buffer's state: free, or free once a copy's command buffer completed.
enum Idle {
    Done,
    After(Completion),
}

impl Idle {
    /// Some when free now.
    fn poll(&self) -> Option<()> {
        match self {
            Idle::Done => Some(()),
            Idle::After(c) => c.poll().map(|_| ()),
        }
    }

    /// Waits (at most `t`) until free; None if it is not.
    fn wait(&self, t: Duration) -> Option<()> {
        match self {
            Idle::Done => Some(()),
            Idle::After(c) => c.wait_for(t).map(|_| ()),
        }
    }
}

impl SurfacePresenter {
    pub fn new(device: vmmate_metal::Device) -> Result<SurfacePresenter, String> {
        let queue = Arc::new(device.new_queue()?);
        Ok(SurfacePresenter {
            device,
            queue,
            presenter: None,
            targets: TargetBuffers::default(),
            staging: Vec::new(),
        })
    }

    pub fn device(&self) -> &vmmate_metal::Device {
        &self.device
    }

    /// Copies `t.src` of `src` (4-byte BGRA pixels) into `t`'s memory on the GPU and
    /// publishes it from the presenter thread; returns the present's number (see
    /// [`Self::completed`]). Whatever wrote `src` must already be submitted to the GPU
    /// (OpenGL: flushed; Apple's driver then orders the copy after it on the IOSurface,
    /// as winemagic's GL present tests check). Waits only to throttle
    /// ([`MAX_QUEUED`] outstanding).
    pub fn present(&mut self, src: &vmmate_metal::Texture, t: GpuTarget) -> Result<u64, String> {
        self.present_swapped(src, t, false)
    }

    /// [`Self::present`] with red and blue swapped on the way when `swap_rb` (an RGBA
    /// source into the BGRX frame).
    pub fn present_swapped(
        &mut self,
        src: &vmmate_metal::Texture,
        t: GpuTarget,
        swap_rb: bool,
    ) -> Result<u64, String> {
        self.present_converted(src, t, swap_rb, true)
    }

    /// [`Self::present_swapped`] of an image that may need converting into the frame's
    /// pixels ([`frame_conversion`]; `linear`: a float image holds linear light).
    pub fn present_converted(
        &mut self,
        src: &vmmate_metal::Texture,
        t: GpuTarget,
        swap_rb: bool,
        linear: bool,
    ) -> Result<u64, String> {
        check_copy(src, &t, swap_rb)?;
        let mut cb = self.queue.command_buffer();
        let (device, targets) = (&self.device, &mut self.targets);
        let e = encode_gated_copy(
            device,
            targets,
            &mut self.presenter,
            &mut cb,
            (src, &t),
            (swap_rb, linear),
        )?;
        if let Some(p) = self.presenter.as_ref() {
            p.encode_finish(&mut cb, e.reached);
        }
        cb.commit();
        let completion = match cb.completion() {
            Ok(c) => c,
            Err(msg) => {
                e.event.signal(e.go);
                return Err(msg);
            }
        };
        let number = e.reached.div_ceil(2);
        let job = Job {
            reached: e.reached,
            gated: true,
            completion,
            publish: e.copied.is_ok().then_some(t.publish),
            keep: vec![t.keep, e.buf as KeepAlive],
            staged: e.staged,
            queued: None,
        };
        if let Some(p) = self.presenter.as_mut() {
            p.submit(job);
        }
        e.copied.map(|()| number)
    }

    /// Presents `src` into `layer` (a winemac desktop window's `CAMetalLayer`)
    /// through the layer's feed ([`crate::feed`]), as the executor's layer Presents
    /// do: the GPU copies it into a feed slot (after whatever wrote `src`, as for
    /// [`Self::present`]) and the feed thread draws the newest image into a drawable at the
    /// compositor's pace, so the caller never waits for a drawable. Returns the present's
    /// number (see [`Self::completed`]: `src` may be written again once that count reaches
    /// it) and, for `sync_interval` > 0, the wait until the feed took the previous image,
    /// which the caller does after releasing this presenter (other windows present
    /// meanwhile); the layer then presents in step with the display.
    pub fn present_layer(
        &mut self,
        src: &vmmate_metal::Texture,
        layer: &Arc<vmmate_metal::MetalLayer>,
        sync_interval: u32,
    ) -> Result<(u64, crate::feed::FeedWait), String> {
        let feed = crate::feed::layer_feed(layer)?;
        let w = feed.begin(src.format(), src.width(), src.height())?;
        self.present_layer_write(src, &feed, w, sync_interval)
    }

    /// [`Self::present_layer`] through a presenter shared by the process's windows (GL's):
    /// the feed's slot is taken first, without `presenter`'s lock
    /// ([`crate::LayerFeed::begin`] waits up to seconds for a busy slot; no other window's
    /// present may wait behind that, gfx-v3b), then the copy is encoded under the lock.
    pub fn present_layer_shared(
        presenter: &std::sync::Mutex<SurfacePresenter>,
        src: &vmmate_metal::Texture,
        layer: &Arc<vmmate_metal::MetalLayer>,
        sync_interval: u32,
    ) -> Result<(u64, crate::feed::FeedWait), String> {
        let feed = crate::feed::layer_feed(layer)?;
        let w = feed.begin(src.format(), src.width(), src.height())?;
        let mut p = presenter
            .lock()
            .map_err(|_| "presenter poisoned".to_string())?;
        p.present_layer_write(src, &feed, w, sync_interval)
    }

    /// Copies `src` into the slot `w` of `feed` took and posts it.
    fn present_layer_write(
        &mut self,
        src: &vmmate_metal::Texture,
        feed: &Arc<crate::LayerFeed>,
        w: crate::feed::FeedWrite,
        sync_interval: u32,
    ) -> Result<(u64, crate::feed::FeedWait), String> {
        if self.presenter.is_none() {
            self.presenter = Some(Presenter::new(&self.device)?);
        }
        let Some(presenter) = self.presenter.as_mut() else {
            return Err("no presenter".into());
        };
        // Numbered like the frame copies so `completed` covers both kinds, but not gated:
        // the slot has no reader to lock out, and a gate would stall the GPU for a CPU
        // wake-up every frame. The presenter thread only counts the copy's completion.
        let (event, reached, go) = presenter.next_gate();
        let mut cb = self.queue.command_buffer();
        let b = ((0, 0, 0), (src.width(), src.height(), 1));
        let copied = cb
            .blit()
            .copy_texture(src, (0, 0), b, w.texture(), (0, 0), (0, 0, 0));
        w.signal_in(&mut cb);
        presenter.encode_finish(&mut cb, reached);
        cb.commit();
        let completion = match cb.completion() {
            Ok(c) => c,
            Err(msg) => {
                event.signal(go);
                return Err(msg);
            }
        };
        presenter.submit(Job {
            reached,
            gated: false,
            completion,
            publish: None,
            keep: Vec::new(),
            staged: None,
            queued: None,
        });
        copied?;
        let (_, wait) = crate::feed::post(feed, w, sync_interval);
        Ok((reached.div_ceil(2), wait))
    }

    /// [`Self::present_layer`] of CPU pixels (`width` x `height` BGRA rows, bottom-up as GL
    /// reads them when `bottom_up`): the copy fallback when the source cannot be shared with
    /// Metal (no IOSurface zero copy). The bytes are copied once, into a reused staging
    /// buffer, before this returns; the GPU flips the rows in the copy into the feed's slot.
    /// Returns the vsync wait as [`Self::present_layer`] does.
    pub fn present_layer_bytes(
        &mut self,
        bgra: &[u8],
        (width, height): (u32, u32),
        bottom_up: bool,
        layer: &Arc<vmmate_metal::MetalLayer>,
        sync_interval: u32,
    ) -> Result<crate::feed::FeedWait, String> {
        let (feed, w) = Self::bytes_slot(bgra, (width, height), layer)?;
        self.present_bytes_write(bgra, (width, height), bottom_up, (&feed, w), sync_interval)
    }

    /// [`Self::present_layer_bytes`] through a shared presenter: the slot is taken without
    /// its lock, as [`Self::present_layer_shared`] does.
    pub fn present_layer_bytes_shared(
        presenter: &std::sync::Mutex<SurfacePresenter>,
        bgra: &[u8],
        (width, height): (u32, u32),
        bottom_up: bool,
        layer: &Arc<vmmate_metal::MetalLayer>,
        sync_interval: u32,
    ) -> Result<crate::feed::FeedWait, String> {
        let (feed, w) = Self::bytes_slot(bgra, (width, height), layer)?;
        let mut p = presenter
            .lock()
            .map_err(|_| "presenter poisoned".to_string())?;
        p.present_bytes_write(bgra, (width, height), bottom_up, (&feed, w), sync_interval)
    }

    /// The feed slot for [`Self::present_layer_bytes`] (the length checked first).
    fn bytes_slot(
        bgra: &[u8],
        (width, height): (u32, u32),
        layer: &Arc<vmmate_metal::MetalLayer>,
    ) -> Result<(Arc<crate::LayerFeed>, crate::feed::FeedWrite), String> {
        let len = width as usize * 4 * height as usize;
        if width == 0 || height == 0 || bgra.len() < len {
            return Err("layer pixels: short buffer".into());
        }
        let feed = crate::feed::layer_feed(layer)?;
        let w = feed.begin(vmmate_metal::PixelFormat::Bgra8Unorm, width, height)?;
        Ok((feed, w))
    }

    fn present_bytes_write(
        &mut self,
        bgra: &[u8],
        (width, height): (u32, u32),
        bottom_up: bool,
        (feed, w): (&Arc<crate::LayerFeed>, crate::feed::FeedWrite),
        sync_interval: u32,
    ) -> Result<crate::feed::FeedWait, String> {
        let pitch = width as usize * 4;
        let len = pitch * height as usize;
        // A staging buffer no copy still reads: each holds the completion of its last copy
        // (a buffer is never written while that copy may run). At most 3 are kept; when all
        // are busy the oldest is waited for (bounded), and one that does not complete in
        // time is dropped (the command buffer keeps it alive until done) for a fresh one.
        let free = self
            .staging
            .iter()
            .position(|(b, c)| b.len() >= len && c.poll().is_some());
        let i = match free {
            Some(i) => i,
            None if self.staging.len() < 3 => {
                self.staging
                    .push((self.device.new_buffer(len)?, Idle::Done));
                self.staging.len() - 1
            }
            None => {
                let i = 0;
                if self.staging[i].1.wait(Duration::from_secs(2)).is_none()
                    || self.staging[i].0.len() < len
                {
                    self.staging[i] = (self.device.new_buffer(len)?, Idle::Done);
                }
                i
            }
        };
        self.staging[i].0.write(0, &bgra[..len])?;
        let mut cb = self.queue.command_buffer();
        {
            let blit = cb.blit();
            let staging = &self.staging[i].0;
            if bottom_up {
                // one row per copy, the last row first: the flip costs the GPU nothing
                for y in 0..height {
                    let src = (height - 1 - y) as usize * pitch;
                    blit.copy_buffer_to_box(
                        staging,
                        src,
                        (pitch, pitch),
                        w.texture(),
                        0,
                        0,
                        ((0, y, 0), (width, 1, 1)),
                    )?;
                }
            } else {
                blit.copy_buffer_to_box(
                    staging,
                    0,
                    (pitch, len),
                    w.texture(),
                    0,
                    0,
                    ((0, 0, 0), (width, height, 1)),
                )?;
            }
        }
        w.signal_in(&mut cb);
        cb.commit();
        // (completion() of a committed buffer cannot fail; if it did, the buffer is not
        // known to be free: it is replaced and the command buffer keeps the old one alive)
        match cb.completion() {
            Ok(c) => self.staging[i].1 = Idle::After(c),
            Err(_) => self.staging[i] = (self.device.new_buffer(len)?, Idle::Done),
        }
        Ok(crate::feed::post(feed, w, sync_interval).1)
    }

    /// [`Self::present_layer`] of an image stored bottom-up (an OpenGL drawable's colour
    /// buffer, as an IOSurface texture), flipped row by row by the GPU; nothing waits for
    /// the copy (the source is the app's to keep drawing into: a single-buffered window shows
    /// what it holds, as on Windows). Whatever wrote `src` must already be submitted.
    pub fn present_layer_flipped(
        &mut self,
        src: &vmmate_metal::Texture,
        layer: &Arc<vmmate_metal::MetalLayer>,
    ) -> Result<(), String> {
        let feed = crate::feed::layer_feed(layer)?;
        let w = feed.begin(src.format(), src.width(), src.height())?;
        self.present_flipped_write(src, &feed, w)
    }

    /// [`Self::present_layer_flipped`] through a shared presenter: the slot is taken
    /// without its lock, as [`Self::present_layer_shared`] does.
    pub fn present_layer_flipped_shared(
        presenter: &std::sync::Mutex<SurfacePresenter>,
        src: &vmmate_metal::Texture,
        layer: &Arc<vmmate_metal::MetalLayer>,
    ) -> Result<(), String> {
        let feed = crate::feed::layer_feed(layer)?;
        let w = feed.begin(src.format(), src.width(), src.height())?;
        let p = presenter
            .lock()
            .map_err(|_| "presenter poisoned".to_string())?;
        p.present_flipped_write(src, &feed, w)
    }

    fn present_flipped_write(
        &self,
        src: &vmmate_metal::Texture,
        feed: &Arc<crate::LayerFeed>,
        w: crate::feed::FeedWrite,
    ) -> Result<(), String> {
        let (width, height) = (src.width(), src.height());
        let mut cb = self.queue.command_buffer();
        {
            let blit = cb.blit();
            for y in 0..height {
                blit.copy_texture(
                    src,
                    (0, 0),
                    ((0, height - 1 - y, 0), (width, 1, 1)),
                    w.texture(),
                    (0, 0),
                    (0, y, 0),
                )?;
            }
        }
        w.signal_in(&mut cb);
        cb.commit();
        let _ = crate::feed::post(feed, w, 0);
        Ok(())
    }

    /// Presents published (or failed) so far: present `n` no longer reads its source
    /// once this reaches `n`.
    pub fn completed(&self) -> u64 {
        self.presenter.as_ref().map_or(0, Presenter::completed)
    }

    /// Waits (at most `timeout`) until [`Self::completed`] reaches `n`; whether it did.
    pub fn wait_completed(&self, n: u64, timeout: Duration) -> bool {
        self.presenter
            .as_ref()
            .is_none_or(|p| p.wait_completed(n, timeout))
    }

    /// The present count as a handle of its own, to wait on without holding the presenter
    /// (None before the first present: nothing to wait for).
    pub fn completions(&self) -> Option<Completions> {
        self.presenter
            .as_ref()
            .map(|p| Completions(Arc::clone(&p.done)))
    }
}

/// [`SurfacePresenter`]'s present count, shared with its presenter thread: waiting on it
/// holds no lock of the presenter's (other windows' presents go on).
#[derive(Clone)]
pub struct Completions(Arc<Done>);

impl Completions {
    /// Presents published (or failed) so far.
    pub fn completed(&self) -> u64 {
        self.0.count.lock().map(|n| *n).unwrap_or(0)
    }

    /// Waits (at most `timeout`) until [`Self::completed`] reaches `n`; whether it did.
    pub fn wait(&self, n: u64, timeout: Duration) -> bool {
        let Ok(g) = self.0.count.lock() else {
            return false;
        };
        if *g >= n {
            return true;
        }
        let t0 = vmmate_metal::timing::start();
        let r = self
            .0
            .cv
            .wait_timeout_while(g, timeout, |c| *c < n)
            .is_ok_and(|(c, _)| *c >= n);
        vmmate_metal::timing::waited(t0);
        r
    }
}

/// The presenter publishes frames, like a compositor: on a loaded Mac a default-QoS
/// thread can wait milliseconds for a core after its GPU completion, which showed as
/// uneven frame times. It does almost nothing per frame.
fn user_interactive() {
    #[cfg(target_os = "macos")]
    // SAFETY: sets the calling thread's own QoS class.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
    }
}

/// Longest wait for `reached` before checking whether the command buffer failed (a
/// failed buffer never signals).
const REACHED_POLL: Duration = Duration::from_millis(50);

/// A present's command buffer failed (its copy did not land): the first few failures
/// are logged (stderr = the engine log), later ones every 1000th, so a frame that never
/// shows is diagnosable without flooding the log (the sink falls back on its own).
fn report_failure(publishing: bool, err: &str) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static FAILED: AtomicU64 = AtomicU64::new(0);
    let n = FAILED.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 3 || n.is_multiple_of(1000) {
        eprintln!(
            "vmmate-gpu presenter: present copy failed ({n} so far, published {publishing}): {err}"
        );
    }
}

/// Longest the GPU waits at a gate (seconds) before its command buffer fails by itself (the
/// copy is then dropped: at worst one stale frame, never a blocked queue).
pub(crate) const GATE_TIMEOUT_S: u32 = 5;

/// Short limit without a sign of life before the presenter gives up waiting for `reached`
/// (before the GPU's own gate timeout) and opens the gate anyway; while the awaited work or
/// earlier work is on the GPU (and the presenter is not closing) the wait extends to
/// [`vmmate_metal::hold::handed_limit`].
const REACHED_GIVE_UP: Duration = Duration::from_secs(4);

/// Waits until a gated job's command buffer reaches its gate or its completion is known (a
/// failed buffer never reaches it). Gives up after [`REACHED_GIVE_UP`] without a sign of life,
/// or [`vmmate_metal::hold::handed_limit`] while the awaited work or earlier work is on the
/// GPU (unless closing), logging a failure and opening the gate anyway. Returns whether the
/// frame batch of a copy-queue job was seen to fail (copyq rule 6).
fn wait_reached(event: &SharedEvent, job: &Job) -> bool {
    if event.signaled_value() >= job.reached {
        return false;
    }
    let mut frame_failed = false;
    let reached =
        vmmate_metal::hold::blocking_alive(event, job.reached, REACHED_GIVE_UP).wait(|left| {
            let start = std::time::Instant::now();
            loop {
                let rem = left.saturating_sub(start.elapsed());
                let t = std::time::Instant::now();
                if event.wait(
                    job.reached,
                    REACHED_POLL.min(rem).max(Duration::from_millis(1)),
                ) {
                    return true;
                }
                if job.completion.poll().is_some() {
                    return true; // failed (or completed without reaching: nothing to gate)
                }
                if let Some(q) = &job.queued
                    && matches!(q.frame.as_ref().and_then(|f| f.poll()), Some(Err(_)))
                {
                    frame_failed = true;
                }
                if start.elapsed() >= left {
                    return false;
                }
                // A wait that fails at once (an error, not a timeout) must not make this a
                // busy loop.
                if t.elapsed() < Duration::from_millis(1) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        });
    if !reached {
        report_failure(job.publish.is_some(), "the GPU never reached the gate");
    }
    frame_failed
}

/// `VMMATE_PRESENT_EVENT_WAIT` (on unless `=0`): the presenter thread waits for each Present's
/// completion on its `finished` event ([`wait_finished`]); `=0` polls the status as before (P-1).
fn event_wait() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        vmmate_brand::var("VMMATE_PRESENT_EVENT_WAIT")
            .ok()
            .as_deref()
            != Some("0")
    })
}

/// Longest kernel wait on `finished` before the buffer's status is checked (a failed buffer
/// never signals; a buffer of another queue may signal a later number first).
const FINISH_POLL: Duration = Duration::from_millis(5);

/// Waits until the `number`-th Present's command buffer (`completion`) completes: when
/// [`event_wait`] is on, in the kernel on `finished` (which the buffer sets to `number` as its
/// last command) and then on `completion`; otherwise by polling `completion`. Gives up after
/// [`crate::fences::GPU_WAIT`] without a sign of life, or [`vmmate_metal::hold::handed_limit`]
/// while the awaited work or earlier work is on the GPU (unless closing), returning `None` only
/// if it ran out.
fn wait_finished(
    finished: &SharedEvent,
    completion: &Completion,
    number: u64,
) -> Option<Result<(), String>> {
    if let Some(r) = completion.poll() {
        return Some(r);
    }
    let alive = vmmate_metal::hold::blocking_alive(finished, number, crate::fences::GPU_WAIT);
    if event_wait() {
        alive.wait(|left| {
            let start = std::time::Instant::now();
            loop {
                if completion.poll().is_some() {
                    return true;
                }
                let rest = left.saturating_sub(start.elapsed());
                if finished.signaled_value() >= number {
                    return completion.wait_for(rest).is_some();
                }
                if rest.is_zero() {
                    return false;
                }
                // at least 1 ms: `timeoutMS` rounds down, and 0 would spin to the deadline
                finished.wait(number, FINISH_POLL.min(rest).max(Duration::from_millis(1)));
            }
        });
    } else {
        alive.wait(|left| completion.wait_for(left).is_some());
    }
    completion.poll()
}

fn run(event: &SharedEvent, finished: &SharedEvent, rx: &Receiver<(Job, Stamp)>, done: &Done) {
    for (job, stamp) in rx {
        let go = job.reached + 1;
        // An ungated job never signals `reached`: its gate value is only passed (the event
        // stays monotonic for the gated ones after it).
        let frame_failed = job.gated && wait_reached(event, &job);
        let mut publish = job.publish;
        // A direct copy writes the target while the GPU runs: lock first. A staged one
        // writes it here on the CPU once the GPU is done.
        if job.staged.is_none()
            && let Some(p) = publish.as_mut()
        {
            p.begin();
        }
        event.signal(go);
        // Bounded by `GPU_WAIT` (or `handed_limit()` while work is on the GPU, unless closing):
        // the gate opened, so the buffer runs to its end or fails; a hang is reported instead of
        // blocking the presenter forever.
        let waited = wait_finished(finished, &job.completion, job.reached.div_ceil(2));
        let mut hung = waited.is_none();
        let result =
            waited.unwrap_or_else(|| Err("the present's GPU work did not complete in time".into()));
        // The snapshot holds the frame only if the frame's batch completed (rule 6): it
        // signalled `ready` as its last command, so it is done or about to be.
        let result = match &job.queued {
            Some(_) if frame_failed => Err("the frame's batch failed".into()),
            Some(q) if !q.snapped => Err("the snapshot was not encoded".into()),
            Some(Queued {
                frame: Some(frame), ..
            }) if result.is_ok() => match frame.wait_for(crate::fences::GPU_WAIT) {
                Some(r) => r.map_err(|e| format!("the frame's batch failed: {e}")),
                None => {
                    hung = true;
                    Err("the frame's batch did not complete in time".into())
                }
            },
            _ => result,
        };
        if let Err(e) = &result {
            report_failure(publish.is_some(), e);
        }
        if let (Some(s), Some(p)) = (&job.staged, publish.as_mut()) {
            p.begin();
            if result.is_ok() {
                s.copy();
            }
        }
        if let Some(p) = publish {
            p.end(result.is_ok());
        }
        if hung {
            std::mem::forget(job.keep);
        } else {
            drop(job.keep);
        }
        if let Some((submitted, depth)) = stamp
            && let Ok(mut l) = done.latency.lock()
        {
            l.add(depth, submitted.elapsed());
        }
        if let Ok(mut n) = done.count.lock() {
            *n += 1;
            done.cv.notify_all();
        }
    }
}

/// A Present a sink deferred ([`Target::Defer`]): shown by [`crate::Executor::present_deferred`]
/// once `due` passed, unless a newer Present of its window replaced it or a command ran since.
pub(crate) struct Deferred {
    pub(crate) due: std::time::Instant,
    /// The executor's `writes` when it was deferred.
    pub(crate) writes: u64,
    pub(crate) op: u16,
    pub(crate) texture: u32,
    pub(crate) tex: Arc<vmmate_metal::Texture>,
    pub(crate) fmt: Shown,
    /// As asked first, marked `deferred`, without a dirty region (the copy is whole).
    pub(crate) info: PresentInfo,
}

/// How a Present's texture is shown: through its window's gamma ramp, as an 8-bit copy first
/// (`convert`), red and blue swapped (`swap`), with its window's HDR output (HDR1), and whether it
/// is a single-sampled 2D texture (`plain`).
#[derive(Clone, Copy)]
pub(crate) struct Shown {
    pub(crate) ramp: Option<[u16; vmmate_gpucmd::cmd::gamma::ENTRIES]>,
    pub(crate) convert: bool,
    pub(crate) swap: bool,
    pub(crate) hdr: vmmate_gpucmd::hdr::Output,
    pub(crate) plain: bool,
}

impl crate::Executor {
    /// Shows a Present's texture where the sink's `target` says: the Present command's path once
    /// the sink chose, and a deferred Present's when it is asked again. `fmt`: the window's gamma
    /// ramp, drawn into an 8-bit copy first (`convert`), red and blue swapped (`swap`).
    #[allow(
        clippy::too_many_arguments,
        reason = "the Present's command, texture, format, info, target and sink are separate inputs"
    )]
    pub(crate) fn present_out(
        &mut self,
        op: u16,
        texture: u32,
        tex: Arc<vmmate_metal::Texture>,
        fmt: Shown,
        info: &PresentInfo,
        target: Target,
        sink: &mut dyn Sink,
        depth: Option<vmmate_upscale::profile::fg::DepthChoice>,
    ) -> Result<(), crate::ExecError> {
        let Shown {
            ramp,
            convert,
            swap,
            hdr,
            plain,
        } = fmt;
        let (hwnd, sync_interval, w, h) = (info.hwnd, info.sync_interval, info.width, info.height);
        let metal = |msg| crate::ExecError::Metal { op, msg };
        // this Present's buffer model (ZeroCopy), never a later one's
        let flip = std::mem::take(&mut self.layer_zc.flip);
        if !matches!(target, crate::Target::Skip)
            && (self.warm.is_some() || (!self.warm_tried && crate::warm::configured().is_some()))
            && sink.visible(hwnd)
        {
            self.warm_present();
        }
        // HDR1: PQ or scRGB into a layer that takes HDR goes as it is (no 8-bit copy)
        let hdr_layer = !hdr.is_sdr()
            && match &target {
                crate::Target::Layer(l) => crate::present::hdr_passthrough(
                    tex.format(),
                    plain,
                    hdr,
                    crate::feed::layer_feed(l).is_ok_and(|f| !f.hdr_refused(hdr.space)),
                ),
                _ => false,
            };
        let shown_hdr = if hdr_layer { hdr } else { Default::default() };
        let tex = if convert && !hdr_layer && !matches!(target, crate::Target::Skip) {
            let pq = ramp.is_none() && crate::present::pq_to_sdr(tex.format(), hdr);
            self.present_convert(op, &tex, ramp.as_ref(), pq)?
        } else {
            tex
        };
        match target {
            crate::Target::Skip | crate::Target::Defer(_) => return Ok(()),
            crate::Target::Layer(l) if tex.samples() == 1 => {
                let overlay = sink.overlay(info.hwnd);
                let feed = crate::feed::layer_feed(&l).map_err(metal)?;
                // ZeroCopy: the image as the app rendered it (no HUD, HDR, depth for generated
                // frames, nor an executor sharing the texture)
                if self.layer_zc.mode() > 0
                    && overlay.is_none()
                    && shown_hdr.is_sdr()
                    && depth.is_none()
                    && !info.shared
                    && !vmmate_upscale::profile::Perf::current().mode.generates()
                    && self.present_layer_zero_copy(
                        op,
                        texture,
                        &tex,
                        &feed,
                        sync_interval,
                        flip,
                    )?
                {
                    self.stats.layer_presents += 1;
                    return Ok(());
                }
                let shown = self.layer_zc.shows_in(&feed);
                self.present_feed_target(
                    op,
                    &tex,
                    &feed,
                    sync_interval,
                    overlay,
                    shown_hdr,
                    depth,
                )?;
                if shown {
                    self.zc_waits(&feed, None);
                }
                self.stats.layer_presents += 1;
                return Ok(());
            }
            crate::Target::Feed(f) if tex.samples() == 1 => {
                self.present_feed_target(
                    op,
                    &tex,
                    &f,
                    sync_interval,
                    None,
                    Default::default(),
                    depth,
                )?;
                self.stats.layer_presents += 1;
                return Ok(());
            }
            crate::Target::Both(l, t) if info.zero_copy => {
                if tex.samples() == 1 {
                    let overlay = sink.overlay(info.hwnd);
                    // The frame copy goes ahead whatever happens to the layer's.
                    match self.present_layer(
                        op,
                        &tex,
                        &l,
                        sync_interval,
                        overlay,
                        Default::default(),
                    ) {
                        Ok(()) => self.stats.layer_presents += 1,
                        Err(e) => self.report(e),
                    }
                }
                let pixels = u64::from(t.src.2) * u64::from(t.src.3);
                self.present_zero_copy(op, texture, &tex, t, swap)?;
                self.stats.zero_copy_presents += 1;
                self.stats.zero_copy_pixels += pixels;
                return Ok(());
            }
            crate::Target::Gpu(t) if info.zero_copy => {
                let pixels = u64::from(t.src.2) * u64::from(t.src.3);
                let partial = info.dirty.is_some_and(|(_, _, dw, dh)| {
                    (t.src.2, t.src.3) != (w, h) && t.src.2 <= dw && t.src.3 <= dh
                });
                self.present_zero_copy(op, texture, &tex, t, swap)?;
                self.stats.zero_copy_presents += 1;
                self.stats.zero_copy_pixels += pixels;
                self.stats.region_presents += u64::from(partial);
                return Ok(());
            }
            _ => {}
        }
        self.note_break(crate::tbdr::BreakCause::Present);
        self.sync(op, crate::SyncCause::Present)?;
        let pitch = w as usize * 4;
        self.readback.resize(pitch * h as usize, 0);
        tex.read((0, 0, w, h), &mut self.readback, pitch)
            .map_err(metal)?;
        if swap {
            for px in self.readback.as_chunks_mut::<4>().0 {
                px.swap(0, 2);
            }
        }
        sink.present(&crate::Frame {
            hwnd,
            width: w,
            height: h,
            sync_interval,
            pixels: &self.readback,
        });
        Ok(())
    }

    /// When the first deferred Present ([`Target::Defer`]) is due; None: none is waiting. The
    /// executor's driver calls [`crate::Executor::present_deferred`] then if nothing kicked it
    /// before.
    pub fn deferred_due(&self) -> Option<std::time::Instant> {
        self.deferred.iter().map(|d| d.due).min()
    }

    /// Asks the sink again for every deferred Present due at `now` and shows each where it
    /// says (a whole copy: the trailing image of a window that stopped presenting). One is
    /// dropped instead when a command other than Present or Fence ran since it was deferred (the
    /// app may be drawing its next frame into the same back buffer: that frame's own Present
    /// lands) or the app destroyed its texture. Commits what it encoded.
    pub fn present_deferred(&mut self, now: std::time::Instant, sink: &mut dyn Sink) {
        if self.stopped.is_some() {
            self.deferred.clear();
            return;
        }
        if !self.deferred.iter().any(|d| d.due <= now) {
            return;
        }
        let _pool = crate::Pool::new();
        let (due, wait): (Vec<_>, Vec<_>) = std::mem::take(&mut self.deferred)
            .into_iter()
            .partition(|d| d.due <= now);
        self.deferred = wait;
        for d in due {
            if d.writes != self.writes {
                continue;
            }
            let live = match self.objects.get(&d.texture) {
                Some(crate::Object::Texture(t, _)) => Arc::ptr_eq(t, &d.tex),
                Some(crate::Object::View(v)) => Arc::ptr_eq(&v.texture, &d.tex),
                _ => false,
            };
            if !live {
                continue;
            }
            let target = sink.target(&d.info);
            if let Target::Defer(due) = target {
                self.deferred.push(Deferred { due, ..d });
                continue;
            }
            if let Err(e) =
                self.present_out(d.op, d.texture, d.tex, d.fmt, &d.info, target, sink, None)
            {
                self.report(e);
            }
        }
        self.commit();
    }
}

#[cfg(test)]
mod layer_feed_tests {
    use std::sync::Arc;
    use std::time::Duration;

    pub(super) fn texture(
        dev: &vmmate_metal::Device,
        format: vmmate_metal::PixelFormat,
        (w, h): (u32, u32),
        storage: vmmate_metal::StorageMode,
    ) -> vmmate_metal::Texture {
        dev.new_texture(&vmmate_metal::TextureDesc {
            ty: vmmate_metal::TextureType::D2,
            format,
            width: w,
            height: h,
            depth: 1,
            levels: 1,
            slices: 1,
            samples: 1,
            usage: vmmate_metal::TextureUsage::SHADER_READ,
            storage,
            cpu_optimized: false,
        })
        .unwrap()
    }

    fn layer(dev: &vmmate_metal::Device) -> Arc<vmmate_metal::MetalLayer> {
        let layer = Arc::new(vmmate_metal::MetalLayer::new_offscreen().expect("layer"));
        layer.set_device(dev);
        // registered for presents, as the display core does for a window's layer
        crate::open_layer_feed(&layer, dev).unwrap();
        layer
    }

    /// The bytes of `t` (4 bytes per pixel unless `bpp` says otherwise).
    fn read(dev: &vmmate_metal::Device, t: &vmmate_metal::Texture, bpp: u32) -> Vec<u8> {
        let (w, h) = (t.width(), t.height());
        let buf = dev.new_buffer((w * h * bpp) as usize).unwrap();
        let q = dev.new_queue().unwrap();
        let mut cb = q.command_buffer();
        cb.blit()
            .copy_texture_to_buffer(t, 0, 0, (0, 0, w, h), &buf, 0, (w * bpp) as usize)
            .unwrap();
        cb.commit();
        cb.wait().unwrap();
        let mut px = vec![0u8; (w * h * bpp) as usize];
        buf.read(0, &mut px).unwrap();
        px
    }

    /// PM3: the fused scaler's Catmull-Rom + RCAS over a vertical step edge (64 | 192, grey)
    /// scaled 8 -> 12 wide stays inside the edge's range (the clamp and the lobe limit: no
    /// ringing), is monotonic across it, and the layer route's RCAS pipelines build for both
    /// 8-bit formats, upright and flipped.
    #[test]
    fn fused_rcas_sharpens_inside_the_edge_range() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = vmmate_metal::Pool::new();
        let dev = vmmate_metal::Device::system_default().expect("Metal device");
        let q = dev.new_queue().unwrap();
        let (sw, sh, dw, dh) = (8u32, 8u32, 12u32, 12u32);
        let src = texture(
            &dev,
            vmmate_metal::PixelFormat::Bgra8Unorm,
            (sw, sh),
            vmmate_metal::StorageMode::Private,
        );
        let px: Vec<u8> = (0..sw * sh)
            .flat_map(|i| {
                let v = if i % sw < sw / 2 { 64u8 } else { 192u8 };
                [v, v, v, 255]
            })
            .collect();
        let staging = dev.new_buffer(px.len()).unwrap();
        staging.write(0, &px).unwrap();
        let out = dev.new_buffer((dw * dh * 4) as usize).unwrap();
        // performance mode's default weight: the process's own is 0 unless a perfmode renders
        // scaled (89b8e9ebe5)
        let sharp = vmmate_upscale::profile::sharpness(&|_: &str| None);
        assert!(sharp > 0.0);
        let k = super::build_fused(&dev, sharp).expect("fused kernel with RCAS");
        let mut cb = q.command_buffer();
        cb.blit()
            .copy_buffer_to_box(
                &staging,
                0,
                ((sw * 4) as usize, px.len()),
                &src,
                0,
                0,
                ((0, 0, 0), (sw, sh, 1)),
            )
            .unwrap();
        super::encode_scale_into(
            &mut cb,
            &k,
            &src,
            &out,
            0,
            (dw * 4) as usize,
            (0, 0, dw, dh),
            (0, 0, dw, dh),
            super::PresentFilter::Bicubic,
        )
        .unwrap();
        cb.commit();
        cb.wait().unwrap();
        let mut got = vec![0u8; (dw * dh * 4) as usize];
        out.read(0, &mut got).unwrap();
        for y in 0..dh as usize {
            let row: Vec<u8> = (0..dw as usize)
                .map(|x| got[(y * dw as usize + x) * 4])
                .collect();
            assert!(
                row.iter().all(|&v| (64..=192).contains(&v)),
                "row {y}: {row:?}"
            );
            assert!(
                row.windows(2).all(|p| p[0] <= p[1]),
                "row {y} not monotonic: {row:?}"
            );
            assert_eq!(
                (row[0], row[dw as usize - 1]),
                (64, 192),
                "flat areas unchanged"
            );
        }
        let mut lp = super::LayerPipelines::default();
        for f in [
            vmmate_metal::PixelFormat::Bgra8Unorm,
            vmmate_metal::PixelFormat::Bgra8UnormSrgb,
        ] {
            for flip in [false, true] {
                lp.get(&dev, f, flip, 0.84).expect("layer RCAS pipeline");
            }
        }
    }

    /// The feed thread takes posted images and presents them into a (window-less) layer;
    /// posting never blocks, a newer image replaces one not yet taken, slots are reused
    /// (bounded), and the registry forgets a released layer.
    #[test]
    fn feed_takes_and_presents_posted_images() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = vmmate_metal::Pool::new();
        let dev = vmmate_metal::Device::system_default().expect("Metal device");
        let queue = dev.new_queue().unwrap();
        let layer = layer(&dev);
        layer.set_display_sync(false);
        let feed = crate::layer_feed(&layer).unwrap();
        assert!(Arc::ptr_eq(&feed, &crate::layer_feed(&layer).unwrap()));
        let src = texture(
            &dev,
            vmmate_metal::PixelFormat::Rgba8Unorm,
            (32, 16),
            vmmate_metal::StorageMode::Private,
        );
        let post = |sync: u32| {
            let w = feed.begin(src.format(), src.width(), src.height()).unwrap();
            let mut cb = queue.command_buffer();
            cb.blit()
                .copy_texture(
                    &src,
                    (0, 0),
                    ((0, 0, 0), (32, 16, 1)),
                    w.texture(),
                    (0, 0),
                    (0, 0, 0),
                )
                .unwrap();
            w.signal_in(&mut cb);
            cb.commit();
            crate::feed::post(&feed, w, sync)
        };
        for n in 1..=20u64 {
            let (m, wait) = post(0);
            assert_eq!(m, n);
            assert!(!wait.is_pending(), "vsync off never waits");
        }
        // the last image is taken (earlier ones may have been replaced)
        feed.wait_taken(20, Duration::from_secs(5));
        assert_eq!(feed.taken(), 20);
        for _ in 21..=24u64 {
            let (_, wait) = post(1);
            assert!(wait.is_pending(), "vsync waits, outside the producer");
            wait.wait();
        }
        feed.wait_taken(24, Duration::from_secs(5));
        assert_eq!(feed.taken(), 24);
        assert!(feed.slots() <= 6, "slots reused: {}", feed.slots());
        // an abandoned write gives its slot back
        let w = feed.begin(src.format(), 32, 16).unwrap();
        drop(w);
        let before = feed.slots();
        for _ in 0..8 {
            let (_, wait) = post(0);
            drop(wait);
        }
        assert!(feed.slots() <= before.max(3) + 1);
        crate::release_layer_feed(&layer);
        assert!(!crate::has_layer_feed(&layer));
        // a present racing the release finds no feed and starts none (nothing would release it)
        assert!(crate::layer_feed(&layer).is_err());
        let mut vk = super::ExternalLayerPresenter::new(dev.clone());
        // SAFETY: a live queue of `dev`.
        assert!(unsafe { vk.present(queue.raw(), &src, &layer, 0) }.is_err());
        assert!(
            !crate::has_layer_feed(&layer),
            "no feed started by a late present"
        );
        let again = crate::open_layer_feed(&layer, &dev).unwrap();
        assert!(!Arc::ptr_eq(&feed, &again), "a new feed after the release");
        crate::release_layer_feed(&layer);
        // everything the feed committed completes
        let mut cb = queue.command_buffer();
        cb.commit();
        cb.wait().unwrap();
    }

    /// GPU: Direct3D, OpenGL and Vulkan presents into one layer share one feed (one thread
    /// calling nextDrawable), and each one's image is what the feed shows next.
    #[test]
    fn one_feed_per_layer_across_presenters() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = vmmate_metal::Pool::new();
        let dev = vmmate_metal::Device::system_default().expect("Metal device");
        let layer = layer(&dev);
        let mut ex = crate::Executor::new(dev.clone()).expect("executor");
        let mut sp = super::SurfacePresenter::new(dev.clone()).expect("presenter");
        let mut vk = super::ExternalLayerPresenter::new(dev.clone());
        let (w, h) = (8u32, 4u32);
        let filled = |v: u8| {
            let t = texture(
                &dev,
                vmmate_metal::PixelFormat::Bgra8Unorm,
                (w, h),
                vmmate_metal::StorageMode::Shared,
            );
            let px = vec![v; (w * h * 4) as usize];
            t.upload_box(0, 0, ((0, 0, 0), (w, h, 1)), &px, (w * 4) as usize, 0)
                .unwrap();
            (t, px)
        };
        let (a, pa) = filled(11);
        ex.present_layer(0, &a, &layer, 0, None, Default::default())
            .unwrap();
        let feed = crate::layer_feed(&layer).unwrap();
        let n = feed.posted();
        let (b, pb) = filled(22);
        let (m, _) = sp.present_layer(&b, &layer, 0).unwrap();
        assert!(sp.wait_completed(m, Duration::from_secs(5)));
        assert_eq!(feed.posted(), n + 1, "the same feed");
        assert_eq!(read(&dev, &feed.last_image().unwrap(), 4), pb);
        let (c, pc) = filled(33);
        let q = dev.new_queue().unwrap();
        // SAFETY: a live queue of `dev`.
        let (k, _) = unsafe { vk.present(q.raw(), &c, &layer, 0) }.unwrap();
        assert!(vk.wait(k, Duration::from_secs(5)));
        assert_eq!(feed.posted(), n + 2, "the same feed");
        assert_eq!(read(&dev, &feed.last_image().unwrap(), 4), pc);
        assert_ne!(pa, pc);
        feed.wait_taken(n + 2, Duration::from_secs(5));
        assert_eq!(feed.taken(), n + 2);
        crate::release_layer_feed(&layer);
        drop(ex);
    }

    /// GPU: a layer Present with an overlay: the slot holds the back buffer with the
    /// overlay over it at its position, clipped, RGBA back buffers with R and B swapped.
    #[test]
    fn layer_present_draws_the_overlay_over_the_copy() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = vmmate_metal::Pool::new();
        let dev = vmmate_metal::Device::system_default().expect("Metal device");
        let mut ex = crate::Executor::new(dev.clone()).expect("executor");
        let layer = layer(&dev);
        layer.set_display_sync(false);
        let (w, h) = (32u32, 16u32);
        let src = texture(
            &dev,
            vmmate_metal::PixelFormat::Rgba8Unorm,
            (w, h),
            vmmate_metal::StorageMode::Shared,
        );
        let zeros = vec![0u8; (w * h * 4) as usize];
        src.upload_box(0, 0, ((0, 0, 0), (w, h, 1)), &zeros, (w * 4) as usize, 0)
            .unwrap();
        // 4x2 at (30, 3): clipped to 2 columns
        let o = super::Overlay {
            bgra: [10u8, 20, 30, 255].repeat(8),
            width: 4,
            height: 2,
            x: 30,
            y: 3,
        };
        ex.present_layer(0, &src, &layer, 0, Some(o), Default::default())
            .unwrap();
        // the copy ran on the executor's queue: done once an empty buffer after it is
        let mut done = ex.queue.command_buffer();
        done.commit();
        done.wait().unwrap();
        let mailbox = crate::layer_feed(&layer)
            .unwrap()
            .last_image()
            .expect("posted image");
        let px = read(&dev, &mailbox, 4);
        let at = |x: u32, y: u32| {
            let i = ((y * w + x) * 4) as usize;
            [px[i], px[i + 1], px[i + 2], px[i + 3]]
        };
        assert_eq!(at(30, 3), [30, 20, 10, 255]);
        assert_eq!(at(31, 4), [30, 20, 10, 255]);
        assert_eq!(at(29, 3), [0, 0, 0, 0]);
        assert_eq!(at(30, 5), [0, 0, 0, 0]);
        assert_eq!(at(30, 2), [0, 0, 0, 0]);
        crate::release_layer_feed(&layer);
        drop(ex);
    }

    /// GPU: the HUD overlay on an RGBA16F (HDR / scRGB) back buffer: half floats of value/255.
    #[test]
    fn layer_present_overlay_on_a_half_float_back_buffer() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = vmmate_metal::Pool::new();
        let dev = vmmate_metal::Device::system_default().expect("Metal device");
        let mut ex = crate::Executor::new(dev.clone()).expect("executor");
        let layer = layer(&dev);
        layer.set_display_sync(false);
        let (w, h) = (16u32, 8u32);
        let src = texture(
            &dev,
            vmmate_metal::PixelFormat::Rgba16Float,
            (w, h),
            vmmate_metal::StorageMode::Shared,
        );
        let zeros = vec![0u8; (w * h * 8) as usize];
        src.upload_box(0, 0, ((0, 0, 0), (w, h, 1)), &zeros, (w * 8) as usize, 0)
            .unwrap();
        let o = super::Overlay {
            bgra: [255u8, 255, 255, 255].repeat(6),
            width: 3,
            height: 2,
            x: 1,
            y: 1,
        };
        ex.present_layer(0, &src, &layer, 0, Some(o), Default::default())
            .unwrap();
        // the copy ran on the executor's queue: done once an empty buffer after it is
        let mut done = ex.queue.command_buffer();
        done.commit();
        done.wait().unwrap();
        let mailbox = crate::layer_feed(&layer)
            .unwrap()
            .last_image()
            .expect("posted image");
        let px = read(&dev, &mailbox, 8);
        let at = |x: u32, y: u32| {
            let i = ((y * w + x) * 8) as usize;
            px[i..i + 8].to_vec()
        };
        assert_eq!(at(1, 1), [0x00, 0x3c].repeat(4), "1.0 in all channels");
        assert_eq!(at(3, 2), [0x00, 0x3c].repeat(4));
        assert_eq!(at(4, 1), vec![0; 8]);
        assert_eq!(at(1, 3), vec![0; 8]);
        crate::release_layer_feed(&layer);
        drop(ex);
    }

    /// An all-0xFF HDR10 struct is dropped (the system's defaults), and raw 0xFF SEI
    /// bytes handed to the layer anyway leave it in PQ with EDR (no exception, no abort).
    #[test]
    fn hdr_metadata_all_ff_is_dropped_and_the_layer_survives_it() {
        vmmate_gpulock::gpu_test_guard!();
        use vmmate_gpucmd::hdr::{Hdr10, Output, Space};
        use vmmate_metal::{EdrMetadata, LayerColor};
        let _pool = vmmate_metal::Pool::new();
        let ff = Hdr10::from_bytes(&[0xFF; Hdr10::BYTES]);
        let m = crate::feed::edr_metadata(&Output {
            space: Space::Pq,
            meta: Some(ff),
        });
        assert_eq!((m.display, m.content), (None, None), "system defaults");
        let dev = vmmate_metal::Device::system_default().expect("Metal device");
        let layer = vmmate_metal::MetalLayer::new_offscreen().expect("layer");
        layer.set_device(&dev);
        layer.set_color(
            LayerColor::Pq,
            Some(&EdrMetadata {
                display: Some([0xFF; 24]),
                content: Some([0xFF; 4]),
                optical_output_scale: 10_000.0,
            }),
        );
        let (color, edr, _) = layer.color_state();
        assert_eq!((color, edr), (Some(LayerColor::Pq), true));
        layer.set_color(LayerColor::Sdr, None);
        assert_eq!(layer.color_state(), (Some(LayerColor::Sdr), false, false));
    }

    /// HDR1 (done means 2): an scRGB swap chain's half floats above 1.0 reach an RGBA16F drawable
    /// of a layer in extended linear sRGB with EDR and metadata; a PQ image goes to a BGR10A2
    /// drawable in the PQ space as it is; the next SDR image puts the layer back.
    #[test]
    fn hdr_layer_presents_keep_values_above_sdr_white() {
        vmmate_gpulock::gpu_test_guard!();
        use vmmate_gpucmd::hdr::{Hdr10, Output, Space};
        use vmmate_metal::{LayerColor, PixelFormat as P};
        let _pool = vmmate_metal::Pool::new();
        let dev = vmmate_metal::Device::system_default().expect("Metal device");
        let mut ex = crate::Executor::new(dev.clone()).expect("executor");
        let layer = layer(&dev);
        layer.set_display_sync(false);
        let feed = crate::layer_feed(&layer).unwrap();
        feed.capture_draws(true);
        let (w, h) = (16u32, 8u32);
        let shown = |n: u64, bpp: u32| {
            let t0 = std::time::Instant::now();
            loop {
                if let Some((m, t)) = feed.captured(Duration::from_secs(2))
                    && m >= n
                {
                    return (t.format(), read(&dev, &t, bpp));
                }
                assert!(
                    t0.elapsed() < Duration::from_secs(5),
                    "image {n} never drawn"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        let image = |format: P, texel: &[u8]| {
            let t = Arc::new(texture(
                &dev,
                format,
                (w, h),
                vmmate_metal::StorageMode::Shared,
            ));
            let px = texel.repeat((w * h) as usize);
            t.upload_box(
                0,
                0,
                ((0, 0, 0), (w, h, 1)),
                &px,
                (w as usize) * texel.len(),
                0,
            )
            .unwrap();
            t
        };
        let settle = |ex: &mut crate::Executor| {
            let mut done = ex.queue.command_buffer();
            done.commit();
            done.wait().unwrap();
        };
        let scrgb = Output {
            space: Space::ScRgb,
            meta: Some(Hdr10 {
                max_mastering: 1000,
                max_cll: 1000,
                ..Hdr10::default()
            }),
        };
        // 2.0 in every colour channel (twice SDR white), alpha 1
        let two = image(
            P::Rgba16Float,
            &[0x00, 0x40, 0x00, 0x40, 0x00, 0x40, 0x00, 0x3c],
        );
        ex.present_layer(0, &two, &layer, 0, None, scrgb).unwrap();
        settle(&mut ex);
        let (f, px) = shown(feed.posted(), 8);
        assert_eq!(f, P::Rgba16Float, "an RGBA16F drawable");
        assert_eq!(
            &px[..8],
            &[0x00, 0x40, 0x00, 0x40, 0x00, 0x40, 0x00, 0x3c],
            "2.0 kept"
        );
        assert_eq!(
            layer.color_state(),
            (Some(LayerColor::ExtendedLinearSrgb), true, true)
        );
        assert!(!feed.hdr_refused(Space::ScRgb));

        // PQ red at code 1023: BGR10A2 keeps red in bits 20-29
        let pq = Output {
            space: Space::Pq,
            meta: None,
        };
        let red = image(P::Rgb10a2Unorm, &(1023u32 | 3 << 30).to_le_bytes());
        ex.present_layer(0, &red, &layer, 0, None, pq).unwrap();
        settle(&mut ex);
        let (f, px) = shown(feed.posted(), 4);
        assert_eq!(f, P::Bgr10a2Unorm);
        let t0 = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
        assert_eq!(((t0 >> 20) & 1023, t0 & 1023, t0 >> 30), (1023, 0, 3));
        assert_eq!(layer.color_state().0, Some(LayerColor::Pq));

        // an SDR image: BGRA8 again, the layer as created
        let sdr = image(P::Bgra8Unorm, &[1, 2, 3, 255]);
        ex.present_layer(0, &sdr, &layer, 0, None, Output::default())
            .unwrap();
        settle(&mut ex);
        let (f, px) = shown(feed.posted(), 4);
        assert_eq!((f, &px[..4]), (P::Bgra8Unorm, &[1u8, 2, 3, 255][..]));
        assert_eq!(layer.color_state(), (Some(LayerColor::Sdr), false, false));
        feed.capture_draws(false);
        crate::release_layer_feed(&layer);
        drop(ex);
    }

    /// GPU: Vulkan-style layer presents (an image another component rendered on its own
    /// queue): the copy runs on that queue after its work (a slow upload committed just
    /// before must land in the slot), numbers grow, `wait` covers every copy, and a texture
    /// made outside the crate is taken through `retain_2d`.
    #[test]
    fn external_layer_presents_follow_the_owner_queue() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = vmmate_metal::Pool::new();
        let dev = vmmate_metal::Device::system_default().expect("Metal device");
        let owner = dev.new_queue().unwrap();
        let mut ex = super::ExternalLayerPresenter::new(dev.clone());
        let layer = layer(&dev);
        let (w, h) = (64u32, 32u32);
        let made = texture(
            &dev,
            vmmate_metal::PixelFormat::Bgra8Unorm,
            (w, h),
            vmmate_metal::StorageMode::Private,
        );
        // SAFETY: a live MTLTexture.
        let image = unsafe { vmmate_metal::Texture::retain_2d(made.raw()) }.expect("2D image");
        assert_eq!((image.width(), image.height()), (w, h));
        assert_eq!(image.format(), vmmate_metal::PixelFormat::Bgra8Unorm);
        let mut last = 0;
        for v in [10u8, 20, 30] {
            // the owner's "frame": a staging upload into the image, committed on its queue
            let px: Vec<u8> = (0..w * h)
                .flat_map(|i| [v, (i % 256) as u8, 3, 255])
                .collect();
            let staging = dev.new_buffer(px.len()).unwrap();
            staging.write(0, &px).unwrap();
            let mut cb = owner.command_buffer();
            cb.blit()
                .copy_buffer_to_box(
                    &staging,
                    0,
                    ((w * 4) as usize, px.len()),
                    &image,
                    0,
                    0,
                    ((0, 0, 0), (w, h, 1)),
                )
                .unwrap();
            cb.commit();
            assert!(owner.settle(Duration::from_secs(5)));
            // SAFETY: `owner` is a live queue of `dev`.
            let (n, _) = unsafe { ex.present(owner.raw(), &image, &layer, 0) }.unwrap();
            assert!(n > last);
            last = n;
            assert!(ex.wait(n, Duration::from_secs(5)));
            let mailbox = crate::layer_feed(&layer).unwrap().last_image().unwrap();
            assert_eq!(
                read(&dev, &mailbox, 4),
                px,
                "frame {v} reached the slot after its upload"
            );
        }
        assert!(ex.pending.len() <= 1, "completed copies are dropped");
        // SAFETY: nil.
        assert!(unsafe { vmmate_metal::Texture::retain_2d(std::ptr::null_mut()) }.is_none());
        crate::release_layer_feed(&layer);
    }

    /// GPU (review finding 4): the app renders on one queue and presents on another, and waits for
    /// the render's semaphore before it presents. On a queue that isn't ours that wait blocks the
    /// app's thread, so the copy is committed after the render ended. The render is held back (by a
    /// CPU-released event): the present must not come through before it. This does not cover an app
    /// that encodes a GPU wait of its own.
    #[test]
    fn external_copy_waits_for_another_queues_render() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = vmmate_metal::Pool::new();
        let dev = vmmate_metal::Device::system_default().expect("Metal device");
        let render_q = dev.new_queue().unwrap();
        let present_q = dev.new_queue().unwrap();
        let mut ex = super::ExternalLayerPresenter::new(dev.clone());
        let layer = layer(&dev);
        let (w, h) = (32u32, 32u32);
        let image = texture(
            &dev,
            vmmate_metal::PixelFormat::Bgra8Unorm,
            (w, h),
            vmmate_metal::StorageMode::Private,
        );
        let gate = dev.new_shared_event().unwrap(); // released by the CPU later
        let semaphore = dev.new_shared_event().unwrap(); // the app's render -> present semaphore
        let px = vec![77u8; (w * h * 4) as usize];
        let staging = dev.new_buffer(px.len()).unwrap();
        staging.write(0, &px).unwrap();
        let mut render = render_q.command_buffer();
        assert!(render.encode_wait_timeout(&gate, 1, 5));
        render
            .blit()
            .copy_buffer_to_box(
                &staging,
                0,
                ((w * 4) as usize, px.len()),
                &image,
                0,
                0,
                ((0, 0, 0), (w, h, 1)),
            )
            .unwrap();
        render.encode_signal(&semaphore, 1);
        render.commit();
        // External present queue (borrowed without a hold): its semaphore wait finishes on the CPU
        // before `ex.present` commits the copy on the same queue.
        let (n, _) = std::thread::scope(|s| {
            let present_thread = s.spawn(|| {
                let _pool = vmmate_metal::Pool::new();
                // SAFETY: `present_q` is a live queue of `dev`.
                let ext = unsafe { vmmate_metal::Queue::retain(present_q.raw()) }.unwrap();
                let mut waits = ext.command_buffer();
                assert!(waits.encode_wait_timeout(&semaphore, 1, 5));
                waits.commit();
                // SAFETY: a live queue of `dev`.
                unsafe { ex.present(present_q.raw(), &image, &layer, 0) }.unwrap()
            });
            std::thread::sleep(Duration::from_millis(100));
            assert!(
                !present_thread.is_finished(),
                "the copy ran before the image was rendered"
            );
            gate.signal(1);
            present_thread.join().unwrap()
        });
        assert!(ex.wait(n, Duration::from_secs(5)));
        render.wait().unwrap();
        let mailbox = crate::layer_feed(&layer).unwrap().last_image().unwrap();
        assert_eq!(read(&dev, &mailbox, 4), px, "the rendered image was copied");
        crate::release_layer_feed(&layer);
    }

    /// GPU: SurfacePresenter's layer presents (winemagic's OpenGL on display "desktop"): the
    /// source lands in the feed's slot unchanged, every present is counted in `completed`
    /// (the source may be reused after it), a vsync present hands its wait to the caller,
    /// the feed takes the last image, and a resize gets a slot of the new size.
    #[test]
    fn surface_presenter_layer_presents() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = vmmate_metal::Pool::new();
        let dev = vmmate_metal::Device::system_default().expect("Metal device");
        let mut sp = super::SurfacePresenter::new(dev.clone()).expect("presenter");
        let layer = layer(&dev);
        let src = |w: u32, h: u32, v: u8| {
            let t = texture(
                &dev,
                vmmate_metal::PixelFormat::Bgra8Unorm,
                (w, h),
                vmmate_metal::StorageMode::Shared,
            );
            let px: Vec<u8> = (0..w * h)
                .flat_map(|i| [v, (i % 251) as u8, 7, 255])
                .collect();
            t.upload_box(0, 0, ((0, 0, 0), (w, h, 1)), &px, (w * 4) as usize, 0)
                .unwrap();
            (t, px)
        };
        let (a, _) = src(24, 10, 1);
        let mut last = 0;
        for i in 0..6 {
            // sync 0: never waits for the feed; sync 1 on the last ones: the caller waits
            let (n, wait) = sp.present_layer(&a, &layer, u32::from(i >= 4)).unwrap();
            assert_eq!(wait.is_pending(), i >= 4);
            wait.wait();
            assert!(n > last, "present numbers grow: {n} after {last}");
            last = n;
        }
        assert!(sp.wait_completed(last, Duration::from_secs(5)));
        let (b, want) = src(13, 9, 200);
        let (n, _) = sp.present_layer(&b, &layer, 0).unwrap();
        assert!(sp.wait_completed(n, Duration::from_secs(5)));
        let feed = crate::layer_feed(&layer).unwrap();
        feed.wait_taken(feed.posted(), Duration::from_secs(5));
        assert_eq!(feed.taken(), 7);
        let mailbox = feed.last_image().expect("posted image");
        assert_eq!((mailbox.width(), mailbox.height()), (13, 9), "resized");
        assert_eq!(read(&dev, &mailbox, 4), want);
        crate::release_layer_feed(&layer);
    }

    /// What a frame feed's output was shown: the bytes of each image, in order.
    struct Recorder {
        dev: vmmate_metal::Device,
        shown: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    }

    impl crate::FrameOut for Recorder {
        fn wait_due(&mut self) {
            std::thread::sleep(Duration::from_millis(20)); // a 50 Hz display
        }

        fn show(&mut self, tex: &Arc<vmmate_metal::Texture>, _: bool) -> Result<(), String> {
            let px = read(&self.dev, tex, 4);
            if let Ok(mut s) = self.shown.lock() {
                s.push(px);
            }
            Ok(())
        }
    }

    /// GPU (gfx-v3 review follow-up): a present through the process's shared Vulkan
    /// presenter takes its feed slot before the presenter's lock. Window A's feed has every
    /// slot busy (copies that never complete: their command buffers are never committed),
    /// so A's present waits about 2 s in `LayerFeed::begin`; window B's present meanwhile
    /// must not wait behind it. With the slot taken under the lock (the gfx-v2 ordering) B
    /// waited the whole 2 s. A's feed also reports the images it could not show.
    #[test]
    fn shared_present_waits_for_a_slot_without_the_lock() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = vmmate_metal::Pool::new();
        let dev = vmmate_metal::Device::system_default().expect("Metal device");
        let q = dev.new_queue().unwrap();
        let recorder = || {
            Box::new(Recorder {
                dev: dev.clone(),
                shown: Arc::default(),
            })
        };
        let stuck = Arc::new(crate::LayerFeed::frame(recorder(), &dev).unwrap());
        let ok = Arc::new(crate::LayerFeed::frame(recorder(), &dev).unwrap());
        let (w, h) = (16u32, 8u32);
        let format = vmmate_metal::PixelFormat::Bgra8Unorm;
        for _ in 0..6 {
            let wr = stuck.begin(format, w, h).unwrap();
            let mut cb = q.command_buffer();
            wr.signal_in(&mut cb);
            let _ = crate::feed::post(&stuck, wr, 0);
            drop(cb); // never committed: the slot's copy never completes
        }
        assert_eq!(stuck.slots(), 6);
        let src = Arc::new(texture(
            &dev,
            format,
            (w, h),
            vmmate_metal::StorageMode::Private,
        ));
        let presenter = Arc::new(std::sync::Mutex::new(super::ExternalLayerPresenter::new(
            dev.clone(),
        )));
        let qa = dev.new_queue().unwrap();
        let a = {
            let (presenter, src, stuck) = (presenter.clone(), src.clone(), stuck.clone());
            let raw = qa.raw() as usize;
            std::thread::spawn(move || {
                let t0 = std::time::Instant::now();
                // SAFETY: a live queue of `dev` (kept by the test until the join).
                let r = unsafe {
                    super::ExternalLayerPresenter::present_shared(
                        &presenter,
                        raw as vmmate_metal::Id,
                        &src,
                        &stuck,
                        0,
                        true,
                    )
                };
                (r.map(|(n, _)| n), t0.elapsed())
            })
        };
        std::thread::sleep(Duration::from_millis(200)); // A is waiting for a slot now
        let t0 = std::time::Instant::now();
        // SAFETY: a live queue of `dev`.
        let (n, _) = unsafe {
            super::ExternalLayerPresenter::present_shared(&presenter, q.raw(), &src, &ok, 0, true)
        }
        .unwrap();
        let b = t0.elapsed();
        assert!(
            b < Duration::from_millis(1000),
            "window B's present waited {b:?} behind window A's slot wait"
        );
        let (ra, ta) = a.join().unwrap();
        assert!(ra.is_ok(), "A presents once its wait ended: {ra:?}");
        assert!(
            ta >= Duration::from_millis(1500),
            "A waited for a busy slot: {ta:?}"
        );
        assert!(presenter.lock().unwrap().wait(n, Duration::from_secs(5)));
        // the feed thread skipped the images whose copies never completed: reported once
        stuck.wait_taken(stuck.posted(), Duration::from_secs(5));
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while !stuck.take_fault() {
            assert!(std::time::Instant::now() < end, "no fault reported");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!stuck.take_fault(), "reported once");
        let mut cb = q.command_buffer();
        cb.commit();
        cb.wait().unwrap();
        let mut cb = qa.command_buffer();
        cb.commit();
        cb.wait().unwrap();
    }

    /// Fills every slot of `feed` with a copy that never completes (its command buffer is
    /// never committed): the next `begin` waits about 2 s for a slot.
    fn stick(feed: &Arc<crate::LayerFeed>, q: &vmmate_metal::Queue, w: u32, h: u32) {
        for _ in 0..6 {
            let wr = feed
                .begin(vmmate_metal::PixelFormat::Bgra8Unorm, w, h)
                .unwrap();
            let mut cb = q.command_buffer();
            wr.signal_in(&mut cb);
            let _ = crate::feed::post(feed, wr, 0);
            drop(cb);
        }
        assert_eq!(feed.slots(), 6);
    }

    /// GPU (gfx-v3b): OpenGL's winemac layer presents through the process's shared
    /// `SurfacePresenter` take the layer feed's slot before the presenter's lock, as Vulkan's
    /// do (`shared_present_waits_for_a_slot_without_the_lock`): window A's layer feed has
    /// every slot stuck, so A's present waits about 2 s for one; window B's present (and its
    /// pixel-copy and flipped variants) must not wait behind it. With the slot taken under
    /// the lock (the order before) B waited the whole 2 s.
    #[test]
    fn gl_layer_present_waits_for_a_slot_without_the_lock() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = vmmate_metal::Pool::new();
        let dev = vmmate_metal::Device::system_default().expect("Metal device");
        let q = dev.new_queue().unwrap();
        let (la, lb) = (layer(&dev), layer(&dev));
        let (w, h) = (16u32, 8u32);
        let stuck = crate::layer_feed(&la).unwrap();
        stick(&stuck, &q, w, h);
        let src = Arc::new(texture(
            &dev,
            vmmate_metal::PixelFormat::Bgra8Unorm,
            (w, h),
            vmmate_metal::StorageMode::Private,
        ));
        let sp = Arc::new(std::sync::Mutex::new(
            super::SurfacePresenter::new(dev.clone()).unwrap(),
        ));
        let a = {
            let (sp, src, la) = (sp.clone(), src.clone(), la.clone());
            std::thread::spawn(move || {
                let t0 = std::time::Instant::now();
                let r = super::SurfacePresenter::present_layer_shared(&sp, &src, &la, 0);
                (r.map(|(n, _)| n), t0.elapsed())
            })
        };
        std::thread::sleep(Duration::from_millis(200)); // A is waiting for a slot now
        let t0 = std::time::Instant::now();
        let (n, _) = super::SurfacePresenter::present_layer_shared(&sp, &src, &lb, 0).unwrap();
        let px = vec![0x40u8; (w * h * 4) as usize];
        let _ = super::SurfacePresenter::present_layer_bytes_shared(&sp, &px, (w, h), true, &lb, 0)
            .unwrap();
        super::SurfacePresenter::present_layer_flipped_shared(&sp, &src, &lb).unwrap();
        let b = t0.elapsed();
        assert!(
            b < Duration::from_millis(1000),
            "window B's GL presents waited {b:?} behind window A's slot wait"
        );
        let (ra, ta) = a.join().unwrap();
        assert!(ra.is_ok(), "A presents once its wait ended: {ra:?}");
        assert!(
            ta >= Duration::from_millis(1500),
            "A waited for a slot: {ta:?}"
        );
        assert!(sp.lock().unwrap().wait_completed(n, Duration::from_secs(5)));
        crate::release_layer_feed(&la);
        crate::release_layer_feed(&lb);
        let mut cb = q.command_buffer();
        cb.commit();
        cb.wait().unwrap();
    }

    /// Records the colour space each image is shown with and fails every show as a timeout.
    struct TimingOut {
        linear: Arc<std::sync::Mutex<Vec<bool>>>,
    }

    impl crate::FrameOut for TimingOut {
        fn wait_due(&mut self) {}

        fn show(&mut self, _: &Arc<vmmate_metal::Texture>, linear: bool) -> Result<(), String> {
            if let Ok(mut l) = self.linear.lock() {
                l.push(linear);
            }
            Err("timed out".into())
        }
    }

    /// GPU (gfx-v3b): each image reaches the feed's output with its swapchain's colour space
    /// (linear light or sRGB-encoded, `present_shared`'s `linear`), and a feed whose images
    /// keep timing out reports that at most once per `FAULT_EVERY` (each report makes a
    /// Vulkan app recreate its swapchain), a fault meanwhile pending until then.
    #[test]
    fn frame_feed_carries_the_colour_space_and_rate_limits_faults() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = vmmate_metal::Pool::new();
        let dev = vmmate_metal::Device::system_default().expect("Metal device");
        let q = dev.new_queue().unwrap();
        let linear = Arc::new(std::sync::Mutex::new(Vec::new()));
        let out = Box::new(TimingOut {
            linear: linear.clone(),
        });
        let feed = Arc::new(crate::LayerFeed::frame(out, &dev).unwrap());
        let src = texture(
            &dev,
            vmmate_metal::PixelFormat::Rgba16Float,
            (16, 8),
            vmmate_metal::StorageMode::Private,
        );
        let presenter = std::sync::Mutex::new(super::ExternalLayerPresenter::new(dev.clone()));
        let shown = |n: usize| {
            let end = std::time::Instant::now() + Duration::from_secs(5);
            while linear.lock().unwrap().len() < n {
                assert!(std::time::Instant::now() < end, "image {n} not shown");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let present = |lin: bool| {
            // SAFETY: a live queue of `dev`.
            let (_, wait) = unsafe {
                super::ExternalLayerPresenter::present_shared(
                    &presenter,
                    q.raw(),
                    &src,
                    &feed,
                    0,
                    lin,
                )
            }
            .unwrap();
            drop(wait);
        };
        present(false);
        shown(1);
        let t0 = std::time::Instant::now();
        assert!(feed.take_fault_at(t0), "the timeout is reported");
        assert!(!feed.take_fault_at(t0), "once");
        present(true);
        shown(2);
        let fe = crate::feed::FAULT_EVERY;
        assert!(
            !feed.take_fault_at(t0 + fe / 2),
            "not again within FAULT_EVERY"
        );
        assert!(
            feed.take_fault_at(t0 + fe),
            "pending, reported after FAULT_EVERY"
        );
        assert!(!feed.take_fault_at(t0 + fe * 3), "nothing new");
        assert_eq!(
            *linear.lock().unwrap(),
            [false, true],
            "colour space per image"
        );
    }

    /// GPU (gfx-v2): Vulkan into a window's winemagic frame. Images copied on the app's
    /// queue into a frame feed ([`crate::LayerFeed::frame`]) reach its output once each copy
    /// completed, the newest one last; immediate presents never wait (many per refresh, only
    /// the newest shown), FIFO presents wait until the feed took the previous image (the
    /// display's pace), and a source may be written again once its copy completed.
    #[test]
    fn frame_feed_shows_external_presents() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = vmmate_metal::Pool::new();
        let dev = vmmate_metal::Device::system_default().expect("Metal device");
        let q = dev.new_queue().unwrap();
        let shown = Arc::new(std::sync::Mutex::new(Vec::new()));
        let feed = Arc::new(
            crate::LayerFeed::frame(
                Box::new(Recorder {
                    dev: dev.clone(),
                    shown: shown.clone(),
                }),
                &dev,
            )
            .unwrap(),
        );
        let mut ex = super::ExternalLayerPresenter::new(dev.clone());
        let (w, h) = (16u32, 8u32);
        let image = |v: u8| {
            let t = texture(
                &dev,
                vmmate_metal::PixelFormat::Bgra8Unorm,
                (w, h),
                vmmate_metal::StorageMode::Shared,
            );
            let px = vec![v; (w * h * 4) as usize];
            t.upload_box(0, 0, ((0, 0, 0), (w, h, 1)), &px, (w * 4) as usize, 0)
                .unwrap();
            (t, px)
        };
        // immediate: 30 presents in a burst never wait (well under 30 refreshes)
        let t0 = std::time::Instant::now();
        let mut last = 0;
        let mut want = Vec::new();
        for i in 0..30u8 {
            let (src, px) = image(i + 1);
            // SAFETY: a live queue of `dev`.
            let (n, wait) = unsafe { ex.present_feed(q.raw(), &src, &feed, 0) }.unwrap();
            assert!(!wait.is_pending(), "an immediate present never waits");
            assert!(n > last);
            last = n;
            want = px;
            assert!(ex.wait(n, Duration::from_secs(5)), "copy {n} completed");
        }
        assert!(
            t0.elapsed() < Duration::from_millis(400),
            "immediate presents waited: {:?}",
            t0.elapsed()
        );
        feed.wait_taken(feed.posted(), Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(100));
        {
            let s = shown.lock().unwrap();
            assert!(!s.is_empty() && s.len() < 30, "{} of 30 shown", s.len());
            assert_eq!(s.last(), Some(&want), "the newest image is shown last");
        }
        // FIFO: each present after the first waits for the feed to take the one before, so
        // 6 presents take at least about 4 refreshes
        let t0 = std::time::Instant::now();
        for i in 0..6u8 {
            let (src, px) = image(100 + i);
            // SAFETY: as above.
            let (n, wait) = unsafe { ex.present_feed(q.raw(), &src, &feed, 1) }.unwrap();
            wait.wait();
            assert!(ex.wait(n, Duration::from_secs(5)));
            want = px;
        }
        assert!(
            t0.elapsed() >= Duration::from_millis(60),
            "FIFO did not wait for the feed: {:?}",
            t0.elapsed()
        );
        feed.wait_taken(feed.posted(), Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(shown.lock().unwrap().last(), Some(&want));
        assert!(feed.slots() <= 6, "slots are reused: {}", feed.slots());
    }

    /// GP2: an external slot is the producer's own texture, drawn in place (flipped when
    /// asked), never copied; it is idle once replaced and drawn; a retired one gives its
    /// texture up and its slot is reused; frame feeds take none.
    #[test]
    fn external_slots_are_drawn_in_place_and_released() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = vmmate_metal::Pool::new();
        let dev = vmmate_metal::Device::system_default().expect("Metal device");
        let q = dev.new_queue().unwrap();
        let l = layer(&dev);
        let feed = crate::layer_feed(&l).unwrap();
        feed.capture_draws(true);
        let (w, h) = (8u32, 4u32);
        let (red, green) = ([0u8, 0, 255, 255], [0u8, 255, 0, 255]);
        // row 0 red, the rest green
        let image = || {
            let t = Arc::new(texture(
                &dev,
                vmmate_metal::PixelFormat::Bgra8Unorm,
                (w, h),
                vmmate_metal::StorageMode::Private,
            ));
            let mut px = Vec::new();
            for y in 0..h {
                for _ in 0..w {
                    px.extend_from_slice(if y == 0 { &red } else { &green });
                }
            }
            let buf = dev.new_buffer(px.len()).unwrap();
            buf.write(0, &px).unwrap();
            let mut cb = q.command_buffer();
            let pitch = (w * 4) as usize;
            cb.blit()
                .copy_buffer_to_box(
                    &buf,
                    0,
                    (pitch, pitch * h as usize),
                    &t,
                    0,
                    0,
                    ((0, 0, 0), (w, h, 1)),
                )
                .unwrap();
            cb.commit();
            cb.wait().unwrap();
            t
        };
        let shown = |n: u64| {
            let t0 = std::time::Instant::now();
            loop {
                if let Some((m, t)) = feed.captured(Duration::from_secs(2))
                    && m >= n
                {
                    return read(&dev, &t, 4);
                }
                assert!(
                    t0.elapsed() < Duration::from_secs(5),
                    "image {n} never drawn"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        let row = |px: &[u8], y: u32| px[(y * w * 4) as usize..][..4].to_vec();
        let (a, b) = (image(), image());
        let (n, _) = crate::post_external(&feed, &a, true, 0).unwrap();
        let px = shown(n);
        assert_eq!(row(&px, 0), green, "flipped: the last row on top");
        assert_eq!(row(&px, h - 1), red);
        assert_eq!(
            (feed.slots(), feed.external_slots()),
            (1, 1),
            "no copy slot"
        );
        let (n, _) = crate::post_external(&feed, &b, false, 0).unwrap();
        let px = shown(n);
        assert_eq!(row(&px, 0), red, "as stored");
        assert!(
            feed.wait_external_idle(&a, Duration::from_secs(2)),
            "a: replaced and drawn"
        );
        // a goes (idle: its texture is dropped now); b is still shown, so it stays
        feed.retire_external(&a);
        assert_eq!(feed.external_slots(), 1);
        let c = image();
        let (n, _) = crate::post_external(&feed, &c, true, 0).unwrap();
        shown(n);
        assert_eq!(feed.slots(), 2, "c took a's retired slot");
        assert!(feed.wait_external_idle(&b, Duration::from_secs(2)));
        let out = Box::new(Recorder {
            dev: dev.clone(),
            shown: Arc::new(std::sync::Mutex::new(Vec::new())),
        });
        let frame = Arc::new(crate::LayerFeed::frame(out, &dev).unwrap());
        assert!(
            crate::post_external(&frame, &a, true, 0).is_err(),
            "frame feeds copy"
        );
        feed.capture_draws(false);
        crate::release_layer_feed(&l);
    }

    /// GP2: a posted external image is busy until the feed takes it or a newer post
    /// replaces it (the feed's takes are held off here, as for a window without drawables), and a
    /// replaced image that was never drawn is idle at once.
    #[test]
    fn posted_external_slot_is_busy_until_replaced() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = vmmate_metal::Pool::new();
        let dev = vmmate_metal::Device::system_default().expect("Metal device");
        let (w, h) = (8u32, 4u32);
        let l = layer(&dev);
        l.set_pixel_format(vmmate_metal::PixelFormat::Bgra8Unorm);
        l.set_drawable_size(w, h);
        let feed = crate::layer_feed(&l).unwrap();
        feed.hold_takes(true);
        let image = || {
            Arc::new(texture(
                &dev,
                vmmate_metal::PixelFormat::Bgra8Unorm,
                (w, h),
                vmmate_metal::StorageMode::Private,
            ))
        };
        let (a, b) = (image(), image());
        let _ = crate::post_external(&feed, &a, true, 0).unwrap();
        let t0 = std::time::Instant::now();
        assert!(
            !feed.wait_external_idle(&a, Duration::from_millis(150)),
            "posted and not taken: busy"
        );
        assert!(
            t0.elapsed() >= Duration::from_millis(140),
            "waited for its timeout"
        );
        let _ = crate::post_external(&feed, &b, true, 0).unwrap();
        assert!(
            feed.wait_external_idle(&a, Duration::ZERO),
            "replaced before it was drawn: idle at once"
        );
        assert!(!feed.wait_external_idle(&b, Duration::ZERO), "b is posted");
        feed.hold_takes(false);
        assert!(
            feed.wait_external_idle(&b, Duration::from_secs(3)),
            "b is drawn once the feed gets a drawable"
        );
        crate::release_layer_feed(&l);
    }
}

#[cfg(test)]
mod conversion_tests {
    use super::frame_conversion;
    use vmmate_metal::PixelFormat as P;

    /// Which images a BGRX frame can show and how (gfx-v3: 10-bit and half-float Vulkan
    /// swap chains were black under the presenter).
    #[test]
    fn frame_conversion_covers_the_presentable_formats() {
        for linear in [false, true] {
            for f in [
                P::Bgra8Unorm,
                P::Bgra8UnormSrgb,
                P::Rgba8Unorm,
                P::Rgba8UnormSrgb,
            ] {
                assert_eq!(
                    frame_conversion(f, linear),
                    Ok(None),
                    "{f:?} copied as it is"
                );
            }
            for f in [P::Rgb10a2Unorm, P::Bgr10a2Unorm] {
                assert_eq!(
                    frame_conversion(f, linear),
                    Ok(Some(P::Bgra8Unorm)),
                    "{f:?}"
                );
            }
        }
        // RGBA16F: linear light (scRGB, VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT) is encoded
        // to sRGB; sRGB-encoded values (VK_COLOR_SPACE_SRGB_NONLINEAR_KHR) pass through
        assert_eq!(
            frame_conversion(P::Rgba16Float, true),
            Ok(Some(P::Bgra8UnormSrgb))
        );
        assert_eq!(
            frame_conversion(P::Rgba16Float, false),
            Ok(Some(P::Bgra8Unorm))
        );
        for f in [
            P::Rgba8Uint,
            P::Rgb10a2Uint,
            P::Depth32Float,
            P::Bc1Rgba,
            P::R8Unorm,
            P::Rgba16Unorm,
            P::Rgba32Float,
            P::Rg11b10Float,
        ] {
            assert!(frame_conversion(f, true).is_err(), "{f:?} cannot be shown");
        }
    }

    /// The formats `Texture::retain_2d` takes (a Vulkan swapchain image's) and those a frame
    /// can show are one list (gfx-v3 review: three were accepted here and refused there).
    #[test]
    fn frame_conversion_matches_the_retained_formats() {
        for f in vmmate_metal::PRESENTABLE_FORMATS {
            assert!(frame_conversion(f, true).is_ok(), "{f:?}");
            assert!(frame_conversion(f, false).is_ok(), "{f:?}");
        }
        // every format a frame can show is one retain_2d takes (the 4-byte and 8-byte
        // colour formats as candidates)
        for f in [
            P::Rgba8Snorm,
            P::Rgba8Uint,
            P::Rgb10a2Uint,
            P::Rg11b10Float,
            P::Rgb9e5Float,
            P::Rg16Float,
            P::Rg16Unorm,
            P::R32Float,
            P::Rgba16Unorm,
            P::Rgba16Snorm,
            P::Rgba16Uint,
            P::Rg32Float,
            P::Rgba32Float,
            P::Bgra8Unorm,
            P::Rgba16Float,
        ] {
            if frame_conversion(f, true).is_ok() {
                assert!(
                    vmmate_metal::PRESENTABLE_FORMATS.contains(&f),
                    "{f:?} shown but never retained"
                );
            }
        }
    }
}

#[cfg(test)]
mod overlay_tests {
    use super::{Overlay, overlay_box, overlay_bytes};
    use vmmate_metal::PixelFormat as P;

    fn o(w: u32, h: u32, x: u32, y: u32) -> Overlay {
        Overlay {
            bgra: (0..w * h).flat_map(|i| [1, 2, 3, i as u8]).collect(),
            width: w,
            height: h,
            x,
            y,
        }
    }

    #[test]
    fn bytes_per_back_buffer_format() {
        vmmate_gpulock::gpu_test_guard!();
        let v = o(2, 1, 0, 0);
        assert_eq!(overlay_bytes(&v, P::Bgra8Unorm), Some(v.bgra.clone()));
        assert_eq!(overlay_bytes(&v, P::Bgra8UnormSrgb), Some(v.bgra.clone()));
        assert_eq!(
            overlay_bytes(&v, P::Rgba8Unorm),
            Some(vec![3, 2, 1, 0, 3, 2, 1, 1])
        );
        assert_eq!(overlay_bytes(&v, P::Rgba8Sint), None);
        // texel 0 is (r, g, b, a) = (3, 2, 1, 0) / 255
        let f16 = overlay_bytes(&v, P::Rgba16Float).unwrap();
        assert_eq!(f16.len(), 2 * 8);
        let ch = |b: &[u8], i: usize| u16::from_le_bytes([b[2 * i], b[2 * i + 1]]);
        // decoded to linear light: 3/255 is in sRGB's linear segment (/ 12.92)
        assert_eq!(
            crate::formats::f16_to_f32(ch(&f16, 0)),
            crate::formats::f16_to_f32(crate::formats::f32_to_f16(3.0 / 255.0 / 12.92))
        );
        let grey = Overlay {
            bgra: vec![0x10, 0x10, 0x10, 255],
            width: 1,
            height: 1,
            x: 0,
            y: 0,
        };
        let g = overlay_bytes(&grey, P::Rgba32Float).unwrap();
        let g0 = f32::from_le_bytes([g[0], g[1], g[2], g[3]]);
        assert!((g0 - 0.005_181).abs() < 1e-5, "{g0}"); // sRGB 16/255 in linear light
        assert_eq!(ch(&f16, 3), 0);
        let white = Overlay {
            bgra: vec![255; 4],
            width: 1,
            height: 1,
            x: 0,
            y: 0,
        };
        assert_eq!(
            overlay_bytes(&white, P::Rgba16Float).unwrap(),
            [0x00, 0x3c].repeat(4),
            "1.0 in half floats"
        );
        assert_eq!(
            overlay_bytes(&white, P::Rgb10a2Unorm).unwrap(),
            u32::MAX.to_le_bytes()
        );
        assert_eq!(
            overlay_bytes(&white, P::Rgba16Unorm).unwrap(),
            vec![0xff; 8]
        );
        assert_eq!(
            overlay_bytes(&white, P::Rgba32Float).unwrap(),
            1.0f32.to_le_bytes().repeat(4)
        );
        let r10 = overlay_bytes(&v, P::Rgb10a2Unorm).unwrap();
        let t0 = u32::from_le_bytes([r10[0], r10[1], r10[2], r10[3]]);
        assert_eq!(t0 & 1023, (3.0f32 / 255.0 * 1023.0).round() as u32);
        assert_eq!(t0 >> 30, 0);
        let mut short = v.clone();
        short.bgra.pop();
        assert_eq!(overlay_bytes(&short, P::Bgra8Unorm), None);
    }

    #[test]
    fn clipped_to_the_image() {
        vmmate_gpulock::gpu_test_guard!();
        assert_eq!(overlay_box(&o(10, 4, 4, 4), 100, 100), Some((4, 4, 10, 4)));
        assert_eq!(overlay_box(&o(10, 4, 4, 4), 8, 6), Some((4, 4, 4, 2)));
        assert_eq!(overlay_box(&o(10, 4, 8, 0), 8, 6), None);
        assert_eq!(overlay_box(&o(10, 4, 0, 6), 8, 6), None);
        assert_eq!(overlay_box(&o(0, 4, 0, 0), 8, 6), None);
    }
}

/// HDR1: the overlay's bytes in a slot of `format` whose image is encoded as `space`
/// (docs/designs/hdr-edr.md): SDR white at reference white (100 nits) in both HDR encodings,
/// PQ codes of BT.2020 light in RGB10A2 and scRGB values (1.25) in RGBA16F; anything else as
/// [`overlay_bytes`].
pub(crate) fn overlay_bytes_hdr(
    o: &Overlay,
    format: vmmate_metal::PixelFormat,
    space: vmmate_gpucmd::hdr::Space,
) -> Option<Vec<u8>> {
    use crate::hdr::{self, Space};
    use vmmate_metal::PixelFormat as P;
    if o.bgra.len() != o.width as usize * o.height as usize * 4 {
        return None;
    }
    let decode = |c: u8| {
        let v = f32::from(c) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    let px = o.bgra.as_chunks::<4>().0.iter();
    match (space, format) {
        (Space::ScRgb, P::Rgba16Float) => {
            let gain = hdr::REFERENCE_WHITE_NITS / hdr::SCRGB_NITS;
            Some(
                px.flat_map(|p| {
                    let a = f32::from(p[3]) / 255.0;
                    [
                        decode(p[2]) * gain,
                        decode(p[1]) * gain,
                        decode(p[0]) * gain,
                        a,
                    ]
                    .map(crate::formats::f32_to_f16)
                })
                .flat_map(u16::to_le_bytes)
                .collect(),
            )
        }
        (Space::Pq, P::Rgb10a2Unorm) => Some(
            px.map(|p| {
                let rgb = hdr::mul(
                    &hdr::BT709_TO_BT2020,
                    [decode(p[2]), decode(p[1]), decode(p[0])],
                );
                let q = |v: f32| {
                    (hdr::nits_to_pq(v * hdr::REFERENCE_WHITE_NITS) * 1023.0).round() as u32
                };
                let a = (f32::from(p[3]) / 255.0 * 3.0).round() as u32;
                q(rgb[0]) | q(rgb[1]) << 10 | q(rgb[2]) << 20 | a << 30
            })
            .flat_map(u32::to_le_bytes)
            .collect(),
        ),
        _ => overlay_bytes(o, format),
    }
}

/// A fullscreen triangle copying texels of a float-readable texture into a BGRA8 target
/// (values clamped to 0..1: an HDR swap chain's SDR range). Float (linear, scRGB) sources
/// draw into a `Bgra8UnormSrgb` target, whose stores encode sRGB; UNORM ones (RGB10A2: already
/// display-encoded) into `Bgra8Unorm`.
const CONVERT_MSL: &str = "#include <metal_stdlib>
using namespace metal;
vertex float4 conv_vs(uint vid [[vertex_id]]) {
    float2 p = float2((vid << 1) & 2, vid & 2);
    return float4(p * 2 - 1, 0, 1);
}
fragment float4 conv_ps(float4 pos [[position]], texture2d<float> t [[texture(0)]]) {
    return saturate(t.read(uint2(pos.xy)));
}
float4 lut(float4 c, constant ushort *ramp) {
    c = saturate(c);
    uint3 i = min(uint3(rint(c.rgb * 255.0)), uint3(255));
    return float4(float(ramp[i.r]), float(ramp[256 + i.g]), float(ramp[512 + i.b]), 65535.0 * c.a)
        / 65535.0;
}
fragment float4 gamma_ps(float4 pos [[position]], texture2d<float> t [[texture(0)]],
                         constant ushort *ramp [[buffer(0)]]) {
    return lut(t.read(uint2(pos.xy)), ramp);
}
float3 pq_nits(float3 e) {
    float3 p = precise::pow(saturate(e), float3(1.0 / 78.84375));
    return 10000.0 * precise::pow(max(p - 0.8359375, 0.0) / (18.8515625 - 18.6875 * p),
                                  float3(1.0 / 0.1593017578125));
}
// HDR1: a PQ (BT.2020) image the window cannot show in EDR, mapped to SDR: 100 nits = 1.0,
// BT.709 primaries, an exponential shoulder above 0.8 (identity below it, slope 1 at the knee,
// approaching 1.0); stored into a Bgra8Unorm_sRGB target, which encodes sRGB.
fragment float4 pq_sdr_ps(float4 pos [[position]], texture2d<float> t [[texture(0)]]) {
    float4 c = t.read(uint2(pos.xy));
    const float3x3 to709 = float3x3(float3(1.660491, -0.124550, -0.018151),
                                    float3(-0.587641, 1.132900, -0.100579),
                                    float3(-0.072850, -0.008349, 1.118730));
    float3 s = to709 * (pq_nits(c.rgb) / 100.0);
    float3 k = select(0.8 + 0.2 * (1.0 - exp(-(s - 0.8) / 0.2)), s, s <= 0.8);
    return float4(max(k, 0.0), saturate(c.a));
}
fragment float4 gamma_srgb_ps(float4 pos [[position]], texture2d<float> t [[texture(0)]],
                              constant ushort *ramp [[buffer(0)]]) {
    float4 c = saturate(t.read(uint2(pos.xy)));
    float3 e = select(1.055 * precise::pow(c.rgb, float3(1.0 / 2.4)) - 0.055, 12.92 * c.rgb,
                      c.rgb <= 0.0031308);
    return lut(float4(e, c.a), ramp);
}
";

/// The convert pass's fragment functions: plain (non-8-bit back buffers), or through a gamma
/// ramp from stored values (`gamma_ps`) or from sRGB-decoded / linear-float ones re-encoded
/// to sRGB first, the values a display would be sent (`gamma_srgb_ps`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum ConvertKind {
    Plain,
    Gamma,
    GammaSrgb,
    /// HDR1: a PQ image mapped to SDR (`pq_sdr_ps`).
    PqSdr,
}

use crate::{ExecError, Executor};
use vmmate_metal::{PixelFormat, Texture, TextureUsage};

/// Images a converted Present cycles through. Reuse is already ordered after the previous
/// frame's copy (every new executor command buffer waits for the layer copies committed so
/// far, `Copies::wait_in`; zero-copy copies run on the executor's queue with tracked hazards;
/// the readback path syncs first): the second image only lets a frame's conversion start
/// while the copy of the one before it still runs.
const CONVERT_IMAGES: usize = 2;

/// `Executor::present_convert`'s pipelines (by target format) and images.
#[derive(Default)]
pub(crate) struct Convert {
    pipes: Vec<((PixelFormat, ConvertKind), vmmate_metal::RenderPipeline)>,
    images: Vec<Arc<Texture>>,
    next: usize,
    /// A shader-readable copy of back buffers created without shader-read usage (reused
    /// while the size and format stay).
    readable: Option<Arc<Texture>>,
}

/// The 8-bit format a non-8-bit back buffer converts into: linear float sources get an sRGB
/// encode (scRGB / linear HDR swap chains would otherwise show too dark).
pub(crate) fn convert_target(src: PixelFormat) -> PixelFormat {
    use PixelFormat::*;
    match src {
        R16Float | Rg16Float | Rgba16Float | R32Float | Rg32Float | Rgba32Float | Rg11b10Float
        | Rgb9e5Float => Bgra8UnormSrgb,
        _ => Bgra8Unorm,
    }
}

impl Executor {
    /// GR1 `Ext::GammaRamp`: window `hwnd`'s Presents go through `ramp` (384 packed words)
    /// from now on, or unchanged again (no words).
    pub(crate) fn set_gamma(
        &mut self,
        hwnd: u64,
        ramp: &vmmate_gpucmd::List<'_, u32>,
    ) -> Result<(), ExecError> {
        let at = self.gamma.iter().position(|(h, _)| *h == hwnd);
        let Some(r) = vmmate_gpucmd::cmd::gamma::unpack(ramp) else {
            if let Some(i) = at {
                self.gamma.remove(i);
            }
            return Ok(());
        };
        match at {
            Some(i) => *self.gamma[i].1 = r,
            None => {
                if self.gamma.len() >= vmmate_gpucmd::cmd::gamma::WINDOWS {
                    self.gamma.remove(0);
                }
                self.gamma.push((hwnd, Box::new(r)));
            }
        }
        Ok(())
    }

    /// HDR1 `Ext::HdrOutput`: window `hwnd`'s Presents are encoded as `space` (a wire
    /// [`vmmate_gpucmd::hdr::Space`], checked by the decoder) with metadata `meta` from now on;
    /// SDR drops the window's entry (today's path). At most [`vmmate_gpucmd::hdr::WINDOWS`]
    /// windows, the oldest dropped first, as the recorder does.
    pub(crate) fn set_hdr(
        &mut self,
        hwnd: u64,
        space: u32,
        meta: &vmmate_gpucmd::List<'_, u32>,
    ) -> Result<(), ExecError> {
        use crate::hdr::{self, Hdr10, Output, Space};
        let out = Output {
            space: Space::from_wire(space).unwrap_or_default(),
            meta: Hdr10::unpack(meta),
        };
        let at = self.hdr.iter().position(|(h, _)| *h == hwnd);
        match (at, out.is_sdr()) {
            (Some(i), true) => {
                self.hdr.remove(i);
            }
            (Some(i), false) => self.hdr[i].1 = out,
            (None, true) => {}
            (None, false) => {
                if self.hdr.len() >= hdr::WINDOWS {
                    self.hdr.remove(0);
                }
                self.hdr.push((hwnd, out));
            }
        }
        Ok(())
    }

    /// An 8-bit BGRA copy of `src` for presenting (a non-8-bit back buffer, or any back
    /// buffer shown through gamma ramp `ramp`), encoded in the frame's command buffer; the
    /// images are reused while the size and format stay. `pq` (HDR1, no ramp): `src` holds PQ
    /// codes, mapped to SDR on the way (`pq_sdr_ps`).
    pub(crate) fn present_convert(
        &mut self,
        op: u16,
        src: &Arc<Texture>,
        ramp: Option<&[u16; vmmate_gpucmd::cmd::gamma::ENTRIES]>,
        pq: bool,
    ) -> Result<Arc<Texture>, ExecError> {
        let metal = |msg| ExecError::Metal { op, msg };
        if src.texture_type() != vmmate_metal::TextureType::D2 || src.samples() != 1 {
            return Err(ExecError::Unsupported {
                op,
                what: "presenting a non-8-bit multisampled or array texture",
            });
        }
        let (w, h) = (src.width(), src.height());
        // a back buffer without shader-read usage is read through a readable copy
        let src = if src.usage().contains(TextureUsage::SHADER_READ) {
            src.clone()
        } else {
            let reuse = self
                .present_conv
                .readable
                .clone()
                .filter(|t| (t.width(), t.height(), t.format()) == (w, h, src.format()));
            let t = match reuse {
                Some(t) => t,
                None => {
                    let t = Arc::new(
                        self.device
                            .new_texture_2d(
                                src.format(),
                                w,
                                h,
                                TextureUsage::SHADER_READ,
                                vmmate_metal::StorageMode::Private,
                            )
                            .map_err(metal)?,
                    );
                    self.present_conv.readable = Some(t.clone());
                    t
                }
            };
            self.note_break(crate::tbdr::BreakCause::Present);
            self.end_encoder();
            let b = ((0, 0, 0), (w, h, 1));
            self.command_buffer()
                .blit()
                .copy_texture(src, (0, 0), b, &t, (0, 0), (0, 0, 0))
                .map_err(metal)?;
            t
        };
        let (fmt, kind) = match ramp {
            None if pq => (PixelFormat::Bgra8UnormSrgb, ConvertKind::PqSdr),
            None => (convert_target(src.format()), ConvertKind::Plain),
            Some(_)
                if matches!(
                    src.format(),
                    PixelFormat::Rgba8UnormSrgb | PixelFormat::Bgra8UnormSrgb
                ) || convert_target(src.format()) == PixelFormat::Bgra8UnormSrgb =>
            {
                (PixelFormat::Bgra8Unorm, ConvertKind::GammaSrgb)
            }
            Some(_) => (PixelFormat::Bgra8Unorm, ConvertKind::Gamma),
        };
        if !self
            .present_conv
            .pipes
            .iter()
            .any(|(k, _)| *k == (fmt, kind))
        {
            let lib = self.device.compile(CONVERT_MSL).map_err(metal)?;
            let (vs, ps) = (
                lib.function("conv_vs").map_err(metal)?,
                lib.function(match kind {
                    ConvertKind::Plain => "conv_ps",
                    ConvertKind::Gamma => "gamma_ps",
                    ConvertKind::GammaSrgb => "gamma_srgb_ps",
                    ConvertKind::PqSdr => "pq_sdr_ps",
                })
                .map_err(metal)?,
            );
            let pipe = self
                .device
                .new_render_pipeline(&vmmate_metal::PipelineDesc {
                    vertex: &vs,
                    fragment: Some(&ps),
                    colors: &[Some(fmt)],
                    depth: None,
                    blend: &[],
                    alpha_to_coverage: false,
                    samples: 1,
                    input_primitive: None,
                    attributes: &[],
                    layouts: &[],
                })
                .map_err(metal)?;
            self.present_conv.pipes.push(((fmt, kind), pipe));
        }
        let c = &mut self.present_conv;
        if c.images
            .first()
            .is_some_and(|t| (t.width(), t.height(), t.format()) != (w, h, fmt))
        {
            c.images.clear();
            c.next = 0;
        }
        let k = c.next % CONVERT_IMAGES;
        c.next = c.next.wrapping_add(1);
        let dst = match c.images.get(k) {
            Some(t) => t.clone(),
            None => {
                let t = Arc::new(
                    self.device
                        .new_texture_2d(
                            fmt,
                            w,
                            h,
                            TextureUsage::RENDER_TARGET | TextureUsage::SHADER_READ,
                            // shared: the readback present path reads it on the CPU
                            vmmate_metal::StorageMode::Shared,
                        )
                        .map_err(metal)?,
                );
                self.present_conv.images.push(t.clone());
                t
            }
        };
        self.note_break(crate::tbdr::BreakCause::Present);
        self.end_encoder();
        let colors = [Some(vmmate_metal::ColorTarget {
            texture: &dst,
            load: vmmate_metal::Load::DontCare,
            layers: vmmate_metal::Layers::SINGLE,
        })];
        self.command_buffer();
        let pipe = self
            .present_conv
            .pipes
            .iter()
            .find(|(k, _)| *k == (fmt, kind))
            .map(|(_, p)| p);
        let (Some(cb), Some(pipe)) = (self.cb.as_mut(), pipe) else {
            return Err(ExecError::NoPass { op });
        };
        let e = cb.render_pass(&vmmate_metal::RenderPass::colors(&colors));
        e.set_pipeline(pipe);
        e.set_fragment_texture(0, &src);
        if let Some(r) = ramp {
            let mut bytes = [0u8; 2 * vmmate_gpucmd::cmd::gamma::ENTRIES];
            for (b, v) in bytes.as_chunks_mut::<2>().0.iter_mut().zip(r) {
                *b = v.to_le_bytes();
            }
            e.set_fragment_bytes(0, &bytes);
        }
        e.draw(vmmate_metal::Primitive::Triangle, 0, 3, 1, 0);
        if let Some(cb) = self.cb.as_mut() {
            cb.end_encoding();
        }
        self.bind.encoder_changed();
        Ok(dst)
    }
}

#[cfg(test)]
mod piece_tests {
    use super::*;

    struct NoPublish;
    impl Publish for NoPublish {
        fn begin(&mut self) {}
        fn end(self: Box<Self>, _ok: bool) {}
    }

    /// A target over a 16 KiB range never touched (check_rect only does arithmetic).
    fn target() -> GpuTarget {
        let keep: KeepAlive = Arc::new(());
        // SAFETY: the pointer is never dereferenced or handed to Metal in these tests.
        unsafe {
            GpuTarget::new(
                16384 as *mut u8,
                16384,
                keep,
                0,
                64 * 4,
                (0, 0, 8, 8),
                Box::new(NoPublish),
            )
        }
    }

    /// HDR1: only PQ in 10-bit and scRGB in half floats, single-sampled, into a layer that takes
    /// HDR go as they are; an SDR window never does (the switch-off table is today's), and only a
    /// PQ 10-bit image is mapped to SDR elsewhere.
    #[test]
    fn hdr_routes() {
        use vmmate_gpucmd::hdr::{Output, Space};
        use vmmate_metal::PixelFormat as P;
        let o = |space| Output { space, meta: None };
        for f in vmmate_metal::PRESENTABLE_FORMATS {
            for plain in [false, true] {
                for layer in [false, true] {
                    assert!(!hdr_passthrough(f, plain, o(Space::Sdr), layer), "{f:?}");
                }
            }
            assert!(!pq_to_sdr(f, o(Space::Sdr)));
            assert!(!pq_to_sdr(f, o(Space::ScRgb)));
        }
        assert!(hdr_passthrough(P::Rgb10a2Unorm, true, o(Space::Pq), true));
        assert!(hdr_passthrough(P::Rgba16Float, true, o(Space::ScRgb), true));
        assert!(!hdr_passthrough(P::Rgba16Float, true, o(Space::Pq), true));
        assert!(!hdr_passthrough(
            P::Rgb10a2Unorm,
            true,
            o(Space::ScRgb),
            true
        ));
        assert!(!hdr_passthrough(P::Bgra8Unorm, true, o(Space::ScRgb), true));
        assert!(
            !hdr_passthrough(P::Rgb10a2Unorm, false, o(Space::Pq), true),
            "multisampled"
        );
        assert!(
            !hdr_passthrough(P::Rgb10a2Unorm, true, o(Space::Pq), false),
            "not a layer"
        );
        assert!(pq_to_sdr(P::Rgb10a2Unorm, o(Space::Pq)));
        assert!(!pq_to_sdr(P::Bgra8Unorm, o(Space::Pq)));
        assert!(
            !pq_to_sdr(P::Bgr10a2Unorm, o(Space::Pq)),
            "DXGI makes no BGR10A2 swap chain"
        );
        assert!(!hdr_passthrough(P::Bgr10a2Unorm, true, o(Space::Pq), true));
    }

    /// HDR1: the HUD in an HDR slot reads as SDR white: PQ codes of 100 nits in RGB10A2,
    /// 1.25 (100 of scRGB's 80 nits) in RGBA16F; SDR slots get today's bytes.
    #[test]
    fn overlay_in_hdr_encodings() {
        use crate::hdr::{self, Space};
        use vmmate_metal::PixelFormat as P;
        let white = Overlay {
            bgra: vec![255; 4],
            width: 1,
            height: 1,
            x: 0,
            y: 0,
        };
        let pq = overlay_bytes_hdr(&white, P::Rgb10a2Unorm, Space::Pq).unwrap();
        let t = u32::from_le_bytes([pq[0], pq[1], pq[2], pq[3]]);
        let code = (hdr::nits_to_pq(100.0) * 1023.0).round() as u32;
        assert_eq!(
            (t & 1023, (t >> 10) & 1023, (t >> 20) & 1023, t >> 30),
            (code, code, code, 3)
        );
        let f16 = overlay_bytes_hdr(&white, P::Rgba16Float, Space::ScRgb).unwrap();
        assert_eq!(&f16[..2], &crate::formats::f32_to_f16(1.25).to_le_bytes());
        assert_eq!(
            &f16[6..8],
            &crate::formats::f32_to_f16(1.0).to_le_bytes(),
            "alpha"
        );
        for (f, s) in [
            (P::Rgb10a2Unorm, Space::Sdr),
            (P::Rgba16Float, Space::Sdr),
            (P::Bgra8Unorm, Space::Pq),
        ] {
            assert_eq!(
                overlay_bytes_hdr(&white, f, s),
                overlay_bytes(&white, f),
                "{f:?} {s:?}"
            );
        }
    }

    #[test]
    fn every_piece_is_checked_against_the_image_and_the_memory() {
        let t = target();
        assert!(check_rect(&t, (64, 64), (0, 0, 8, 8), 0, true).is_ok());
        // a piece outside the image, or past the target memory, or misaligned for the swap
        assert!(check_rect(&t, (64, 64), (60, 0, 8, 8), 0, false).is_err());
        assert!(check_rect(&t, (64, 64), (0, 0, 8, 8), 16384 - 256, false).is_err());
        assert!(check_rect(&t, (64, 64), (0, 0, 8, 8), 2, true).is_err());
        assert!(check_rect(&t, (64, 64), (0, 0, 0, 8), 0, false).is_err());
        let t = target().with_pieces(vec![((8, 0, 8, 8), 32)]);
        assert_eq!(t.extra.len(), 1);
        assert_eq!(t.staged().extra.len(), 1, "staged keeps the pieces");
    }

    #[test]
    fn check_copy_refuses_pieces_with_a_staged_or_scaled_copy() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = vmmate_metal::Device::system_default().expect("Metal device");
        let src = super::layer_feed_tests::texture(
            &dev,
            vmmate_metal::PixelFormat::Bgra8Unorm,
            (64, 64),
            vmmate_metal::StorageMode::Private,
        );
        let piece = || vec![((8, 0, 8, 8), 32)];
        assert!(check_copy(&src, &target().with_pieces(piece()), false).is_ok());
        assert!(check_copy(&src, &target().with_pieces(piece()).staged(), false).is_err());
        assert!(check_copy(&src, &target().with_pieces(piece()).scaled(64, 64), false).is_err());
        let many = vec![((8, 0, 8, 8), 32); MAX_PIECES + 1];
        assert!(check_copy(&src, &target().with_pieces(many), false).is_err());
        assert!(
            check_copy(
                &src,
                &target().with_pieces(vec![((60, 0, 8, 8), 32)]),
                false
            )
            .is_err()
        );
    }
}

/// The convert library compiles with every function
/// (`conv_ps` is the off path's pass for 10-bit and float back buffers, in the same source as
/// the GR1 gamma functions).
#[cfg(test)]
mod convert_msl_tests {
    #[test]
    fn convert_msl_compiles() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = vmmate_metal::Device::system_default().expect("Metal device");
        let lib = dev
            .compile(super::CONVERT_MSL)
            .expect("CONVERT_MSL compiles");
        for f in [
            "conv_vs",
            "conv_ps",
            "gamma_ps",
            "gamma_srgb_ps",
            "pq_sdr_ps",
        ] {
            assert!(lib.function(f).is_ok(), "{f}");
        }
    }
}
