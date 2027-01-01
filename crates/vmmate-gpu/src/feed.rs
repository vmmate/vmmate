//! Window layer feeds: one per `CAMetalLayer`, shared by every API that presents into it
//! (Direct3D through the executor, winemagic's OpenGL through [`crate::SurfacePresenter`],
//! Vulkan through [`crate::ExternalLayerPresenter`]).
//!
//! A feed's thread owns the layer's drawables. Core Animation hands a drawable back only
//! when the compositor is done with it (at most 3), so `nextDrawable` blocks at the
//! compositor's pace; no app thread ever waits there (that held every app at 120 FPS).
//! Producers copy each presented image on their own queue into one of the feed's image
//! slots, signal the slot's event after the copy, commit and post the slot; the thread takes
//! a drawable, takes the newest posted slot, waits (on the CPU, bounded) until its copy
//! completed and draws it on the feed's own queue. Images posted while it waits replace
//! each other: vsync-off presents never block, and the window shows the latest frame at the
//! compositor's rate. A vsync present waits, after the caller released its own locks
//! ([`FeedWait`]), until the previous image was taken.
//!
//! Slots make producers on different queues safe against each other and against the
//! thread's draw: a slot is written again only once its last copy and its last draw have
//! completed (checked through the slot's `ready` event and the feed's `drawn` event, never
//! a GPU wait across queues), and at most one slot is posted and one drawn at a time.
//!
//! A producer whose image already lives in memory Metal can read in place (winemagic's
//! OpenGL drawables with `VMMATE_GL_ZEROBLIT=1`: IOSurfaces, GP2) posts it as an external slot
//! instead ([`post_external`]): no copy, the feed draws the producer's own texture (flipped
//! when asked), and the producer draws into it again only once the feed is done with it
//! ([`LayerFeed::wait_external_idle`]). Whatever wrote the texture must be ordered before
//! the feed's reads when it is posted (OpenGL: flushed).
//!
//! An executor presenting an image its own queue renders (zero-copy flip presents) may draw it
//! into the drawable inside the frame's command buffer instead (VMMATE_PRESENT_INCB,
//! docs/designs/present-incb.md): the thread still makes every `nextDrawable` call, but parks the
//! drawable as a spare ([`LayerFeed::take_spare`]) for the executor to take without blocking.
//!
//! The process keeps one feed per layer in a registry ([`layer_feed`]); the display core
//! drops a layer's feed when the window's last user lets go of the layer
//! ([`release_layer_feed`]).

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use vmmate_gpucmd::dispstats::DisplayStats;
use vmmate_gpucmd::hdr::{Output, Space};
use vmmate_metal::{
    Device, EdrMetadata, LayerColor, MetalLayer, PixelFormat, SharedEvent, Texture,
};

/// How long a vsync present waits for the feed to take the previous image (a hidden or
/// minimised window gets no drawables; its frames are then replaced, not queued).
pub(crate) const TAKE_WAIT: Duration = Duration::from_millis(250);

/// How long the feed thread waits for a posted image's copy before it skips the image,
/// and a producer for a busy slot's last copy and draw (all slots busy: rare).
const READY_WAIT: Duration = Duration::from_secs(2);
/// A layer feed with present feedback and no new image this long reports what it has.
const FEEDBACK_IDLE: Duration = Duration::from_secs(1);
/// How long after the GPU finishes its last draw a remote-context layer feed waits for
/// macOS to report it as shown before drawing the same image once more (`VMMATE_PRESENT_REPEAT`).
const REPEAT_AFTER: Duration = Duration::from_millis(150);
/// How often the feed thread polls whether the GPU finished a draw held for a possible
/// repeat (nothing wakes the condvar on GPU completion).
const GPU_POLL: Duration = Duration::from_millis(10);

/// Image slots per feed: one posted, one being drawn, the rest for producers (several APIs
/// or queues presenting into one layer at once).
const MAX_SLOTS: usize = 6;

/// External slots per feed ([`post_external`]): an OpenGL drawable's chain of 3 surfaces,
/// plus room for a resize or a second drawable while the old surfaces are still in flight.
const MAX_EXTERNAL: usize = 8;

/// How often a feed reports images it could not show ([`LayerFeed::take_fault`]): a stuck
/// GPU makes every image time out, and each report makes a Vulkan app recreate its
/// swapchain, so at most one per second.
pub const FAULT_EVERY: Duration = Duration::from_secs(1);

/// A layer's feed (see the module documentation). Dropping the last handle stops its
/// thread.
pub struct LayerFeed {
    shared: Arc<Shared>,
}

struct Shared {
    state: Mutex<State>,
    cv: Condvar,
    /// The thread's draws, numbered: signalled by the GPU when draw `n` completed.
    drawn: SharedEvent,
    device: Device,
    /// Generated images shown, and ones not shown (a timeout or a failure), performance mode
    /// interp.
    generated: std::sync::atomic::AtomicU64,
    gen_skipped: std::sync::atomic::AtomicU64,
    /// Images drawn once more because macOS did not report them as shown ([`repeat_action`]).
    repeats: std::sync::atomic::AtomicU64,
    /// A layer's feed (draws into drawables); false: a frame feed, which takes no external
    /// slots (its output copies images as they are, it cannot flip them).
    layer: bool,
    /// The layer this feed draws into (None for frame feeds): exposes `CAMetalLayer.residencySet`
    /// for MTL4 in-CB presents (PQ1 H3).
    metal_layer: Option<Arc<MetalLayer>>,
    /// Flush the thread's implicit Core Animation transaction after each present: the layer is
    /// a remote context's root in a process without a run loop (PR1, [`LayerFeed::set_flush`]).
    flush: std::sync::atomic::AtomicBool,
    /// Presents copy their image into a slot in order on the executor's own queue, not on the
    /// layer copy queue ([`LayerFeed::set_copy_in_order`]).
    in_order: std::sync::atomic::AtomicBool,
    /// HDR1: the colour space ([`Space::wire`], 0: none) the layer gave no drawable for
    /// ([`LayerFeed::hdr_refused`]).
    hdr_refused: std::sync::atomic::AtomicU32,
    /// BET-PRESENT S1 present feedback (layer feeds, `VMMATE_PRESENT_FEEDBACK`, default on):
    /// what the display did with each drawn image, from the drawables' presented handlers.
    feedback: Option<Arc<Mutex<DisplayStats>>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Use {
    Free,
    /// A producer is copying into it (between [`LayerFeed::begin`] and [`FeedWrite::post`]).
    Writing,
    /// The newest posted image, not yet taken.
    Posted,
    /// Taken by the thread for its last draw.
    Drawing,
    /// The previous real image, kept by a generating frame feed for the next in-between
    /// image (performance mode interp): not written until the thread lets it go.
    Prev,
}

struct Slot {
    tex: Arc<Texture>,
    /// Signalled with `written` once the slot's last copy completed.
    ready: SharedEvent,
    written: u64,
    /// The draw that last read the slot (0: none).
    drawn: u64,
    usage: Use,
    /// A float image holds linear light (scRGB): sRGB-encoded when shown. Set by each post
    /// ([`FeedWrite::set_linear`]).
    linear: bool,
    /// The producer's own texture ([`post_external`]), never handed out by [`LayerFeed::begin`].
    external: bool,
    /// Drawn upside down (an OpenGL image: bottom-up rows).
    flip_y: bool,
    /// HDR1: how the image is encoded (SDR unless its producer said otherwise at this post,
    /// [`FeedWrite::set_hdr`]).
    hdr: Output,
    /// An external slot its producer let go of ([`LayerFeed::retire_external`]): its texture is
    /// dropped once the feed is done with it, and the slot is reused by the next new image.
    retired: bool,
    /// The depth copy of the image's frame (performance mode interp, B4; kept for reuse) and,
    /// when the last post carried one, whether it is reversed ([`FeedWrite::depth_target`]).
    depth: Option<Arc<Texture>>,
    depth_on: Option<bool>,
    /// `ready` is the producer's event ([`post_external_after`]), never signalled by the feed.
    foreign_ready: bool,
    /// With commits held, whether the copy into this slot was dropped: its `ready` signal comes all
    /// the same, and the image must not be shown.
    failed: Option<vmmate_metal::hold::Failed>,
}

impl Slot {
    /// Whether the feed no longer reads an external slot: not posted, its last draw complete
    /// (`drawn`: the feed's drawn event's value).
    fn external_idle(&self, drawn: u64) -> bool {
        matches!(self.usage, Use::Free | Use::Drawing) && drawn >= self.drawn
    }
}

#[derive(Default)]
struct State {
    slots: Vec<Slot>,
    /// The posted slot and its image number.
    frame: Option<(usize, u64)>,
    /// The last image number handed out.
    posted: u64,
    /// The number of the last image the thread took.
    taken: u64,
    /// The draws numbered so far.
    draws: u64,
    /// The newest posted image (tests read it back).
    last: Option<Arc<Texture>>,
    /// When the posted image was posted (before any vsync wait: the pacer's clock).
    posted_at: Option<Instant>,
    /// The same post's host time (ns, CACurrentMediaTime's clock), with present feedback on.
    posted_ns: u64,
    /// An image was not shown since the last report ([`LayerFeed::take_fault`]): its copy
    /// into the slot, or a frame feed's copy out, did not complete in time.
    fault: bool,
    /// When a fault was last reported.
    reported: Option<Instant>,
    stop: bool,
    /// The texture retired external slots keep (1 x 1), made on first use.
    placeholder: Option<Arc<Texture>>,
    /// Tests: every draw is also drawn into [`Self::captured`] ([`LayerFeed::capture_draws`]).
    capture: bool,
    /// The last captured draw: image number, texture, and the event value its buffer signals.
    captured: Option<(u64, Arc<Texture>, SharedEvent, u64)>,
    /// The newest image's completion when a producer drew it in its own buffer (no slot holds
    /// it: [`LayerFeed::in_cb_committed`]).
    last_ready: Option<(Arc<Texture>, SharedEvent, u64)>,
    /// A drawable the thread took for an in-CB present and drew nothing into.
    spare: Option<Spare>,
    /// A take was asked for since the thread last took a spare ([`LayerFeed::take_spare`]).
    want_spare: bool,
    /// What a spare is taken for: the last SDR image's size and drawable key.
    spare_for: Option<(u32, u32, DrawKey)>,
    /// The thread's last committed draw (aborted draws take a number and never signal it).
    committed: u64,
    /// The last in-CB present's completion, not yet waited for by a feed draw: the thread's next
    /// draw waits for it on the GPU, so its present follows the in-CB one across the two queues.
    incb_done: Option<(SharedEvent, u64)>,
    /// Tests: the thread takes no image while set ([`LayerFeed::hold_takes`]).
    hold: bool,
}

/// The drawable key of an in-CB present of `tex` (SDR; the feed draw's own key for it).
fn in_cb_key(tex: &Texture) -> DrawKey {
    draw_key(
        tex.format(),
        Output::default(),
        srgb_image(tex.format(), true),
        false,
    )
}

/// The drawable format of an in-CB present of `tex` (its pipeline's colour format).
pub(crate) fn in_cb_format(tex: &Texture) -> PixelFormat {
    in_cb_key(tex).format
}

/// A parked drawable ([`State::spare`]) and what it was taken for.
struct Spare {
    drawable: vmmate_metal::Drawable,
    size: (u32, u32),
    key: DrawKey,
}

/// A spare drawable an executor took ([`LayerFeed::take_spare`]): it draws image `n` into it in
/// its own command buffer and presents it there.
pub(crate) struct InCb {
    pub(crate) drawable: vmmate_metal::Drawable,
    pub(crate) format: PixelFormat,
    pub(crate) n: u64,
    pub(crate) capture: bool,
    pub(crate) posted_ns: u64,
}

/// One copy into a feed slot, from [`LayerFeed::begin`] to [`FeedWrite::post`]: the
/// producer copies into [`Self::texture`], encodes [`Self::signal_in`] after the copy in
/// the same command buffer, commits it and posts. Dropped without posting (a failure before
/// the commit), the slot is given back.
pub struct FeedWrite {
    shared: Arc<Shared>,
    slot: usize,
    tex: Arc<Texture>,
    ready: SharedEvent,
    value: u64,
    posted: bool,
    /// [`Self::signal_in`] encoded the ready signal: from then on only the copy's end signals it.
    encoded: std::cell::Cell<bool>,
    /// See [`Slot::failed`].
    failed: std::cell::RefCell<Option<vmmate_metal::hold::Failed>>,
    /// See [`Self::set_linear`].
    linear: bool,
    /// See [`Self::set_hdr`].
    hdr: Output,
    /// See [`Self::depth_target`].
    depth: Option<bool>,
}

/// A vsync present's wait for the feed to take the previous image, done after the caller
/// released its own locks (a hidden window's 250 ms must not stall other windows).
#[must_use]
pub struct FeedWait(Option<(Arc<LayerFeed>, u64)>);

impl FeedWait {
    pub fn none() -> FeedWait {
        FeedWait(None)
    }

    /// Whether there is anything to wait for (a vsync present after the first).
    pub fn is_pending(&self) -> bool {
        self.0.is_some()
    }

    /// Waits (at most [`TAKE_WAIT`]) until the feed took the image before this present.
    pub fn wait(self) {
        if let Some((feed, n)) = self.0 {
            feed.wait_taken(n, TAKE_WAIT);
        }
    }
}

/// Where a frame feed ([`LayerFeed::frame`]) shows its images: a window's winemagic frame
/// (display "desktop" through the presenter, and headless), which has no drawables to pace
/// it. Implemented by the display core.
pub trait FrameOut: Send + 'static {
    /// Waits until the next image is due (at most one per display refresh): the frame's
    /// reader shows one per refresh, so copying more would only cost memory bandwidth.
    fn wait_due(&mut self);

    /// Shows `tex` (its copy into the feed slot completed; `linear`: a float image holds
    /// linear light, [`FeedWrite::set_linear`]): copies it into the window's frame and
    /// returns once that copy completed (or failed), so the slot may be written again.
    /// Err only when the copy did not complete in time (a GPU stall: transient); the feed
    /// reports it to a later present ([`LayerFeed::take_fault`]). Failures that would
    /// repeat on every image (no presenter, a destination the copy refuses) are logged by
    /// the output and are Ok, as is nothing to show it in (no frame yet): reporting those
    /// would make the app recreate its swapchain on every present.
    fn show(&mut self, tex: &Arc<Texture>, linear: bool) -> Result<(), String>;

    /// The reader's refresh period (performance mode's pacer): 60 Hz unless the output knows.
    fn refresh_ns(&self) -> u64 {
        16_666_667
    }

    /// The last [`FrameOut::show`] put its image on screen (Ok is also returned when there
    /// was nothing to show it in): a generated image counts only then.
    fn shown(&self) -> bool {
        true
    }
}

impl LayerFeed {
    fn start(layer: Arc<MetalLayer>, device: &Device) -> Result<LayerFeed, String> {
        let queue = device.new_queue()?;
        let shared = Self::shared(device, Some(layer.clone()))?;
        let s = shared.clone();
        std::thread::Builder::new()
            .name("vmm-layer-feed".into())
            .spawn(move || {
                if s.feedback.is_some() {
                    user_interactive();
                }
                s.run(&layer, &queue)
            })
            .map_err(|e| format!("layer feed thread: {e}"))?;
        Ok(LayerFeed { shared })
    }

    /// A feed whose thread shows the newest posted image through `out` (a window's frame)
    /// at most once per refresh, with the same slots, posting and vsync waits as a layer's
    /// feed: producers copy on their own queue and never wait for the frame's copy. Not in
    /// the layer registry: the caller keeps it (dropping the last handle stops the thread).
    pub fn frame(out: Box<dyn FrameOut>, device: &Device) -> Result<LayerFeed, String> {
        let shared = Self::shared(device, None)?;
        let s = shared.clone();
        std::thread::Builder::new()
            .name("vmm-frame-feed".into())
            .spawn(move || s.run_frame(out))
            .map_err(|e| format!("frame feed thread: {e}"))?;
        Ok(LayerFeed { shared })
    }

    fn shared(
        device: &Device,
        metal_layer: Option<Arc<MetalLayer>>,
    ) -> Result<Arc<Shared>, String> {
        let layer = metal_layer.is_some();
        Ok(Arc::new(Shared {
            state: Mutex::new(State::default()),
            cv: Condvar::new(),
            drawn: device.new_shared_event()?,
            device: device.clone(),
            generated: std::sync::atomic::AtomicU64::new(0),
            gen_skipped: std::sync::atomic::AtomicU64::new(0),
            repeats: std::sync::atomic::AtomicU64::new(0),
            layer,
            metal_layer,
            flush: std::sync::atomic::AtomicBool::new(false),
            in_order: std::sync::atomic::AtomicBool::new(false),
            hdr_refused: std::sync::atomic::AtomicU32::new(0),
            feedback: (layer && present_feedback())
                .then(|| Arc::new(Mutex::new(DisplayStats::new(0)))),
        }))
    }

    /// A slot for an image of `format`, `width` x `height` (its texture replaced when the
    /// size or format changed), free of earlier copies and draws.
    pub fn begin(&self, format: PixelFormat, width: u32, height: u32) -> Result<FeedWrite, String> {
        let sh = &self.shared;
        let mut g = sh.state.lock().map_err(|_| "layer feed poisoned")?;
        let drawn = sh.drawn.signaled_value();
        let idle = |s: &Slot| {
            !s.external
                && s.usage == Use::Free
                && s.ready.signaled_value() >= s.written
                && drawn >= s.drawn
        };
        let fits =
            |s: &Slot| (s.tex.width(), s.tex.height(), s.tex.format()) == (width, height, format);
        let mut busy = None;
        let i = if let Some(i) = g.slots.iter().position(|s| idle(s) && fits(s)) {
            i
        } else if let Some(i) = g.slots.iter().position(idle) {
            g.slots[i].tex = Arc::new(new_slot_texture(&sh.device, format, width, height)?);
            i
        } else if g.slots.iter().filter(|s| !s.external).count() < MAX_SLOTS {
            g.slots.push(Slot {
                tex: Arc::new(new_slot_texture(&sh.device, format, width, height)?),
                ready: sh.device.new_shared_event()?,
                written: 0,
                drawn: 0,
                usage: Use::Free,
                linear: true,
                external: false,
                flip_y: false,
                hdr: Output::default(),
                retired: false,
                depth: None,
                depth_on: None,
                foreign_ready: false,
                failed: None,
            });
            g.slots.len() - 1
        } else {
            // Every slot busy: the free one whose draw is oldest, waited for below.
            let i = (0..g.slots.len())
                .filter(|&i| !g.slots[i].external && g.slots[i].usage == Use::Free)
                .min_by_key(|&i| g.slots[i].drawn)
                .ok_or("layer feed: no free image slot")?;
            let s = &g.slots[i];
            busy = Some((s.ready.retained(), s.written, s.drawn));
            if !fits(s) {
                g.slots[i].tex = Arc::new(new_slot_texture(&sh.device, format, width, height)?);
            }
            i
        };
        let s = &mut g.slots[i];
        s.usage = Use::Writing;
        s.written += 1;
        s.failed = None;
        let w = FeedWrite {
            shared: sh.clone(),
            slot: i,
            tex: s.tex.clone(),
            ready: s.ready.retained(),
            value: s.written,
            posted: false,
            encoded: std::cell::Cell::new(false),
            failed: std::cell::RefCell::new(None),
            linear: true,
            hdr: Output::default(),
            depth: None,
        };
        drop(g);
        if let Some((ready, written, last_draw)) = busy {
            // Outside the lock; the slot is ours (Writing). A timeout only risks a torn
            // image in our own texture (the GPU retains it), never memory.
            ready.wait(written, READY_WAIT);
            sh.drawn.wait(last_draw, READY_WAIT);
        }
        Ok(w)
    }

    /// Waits (at most `wait`) until image `n` was taken.
    pub fn wait_taken(&self, n: u64, wait: Duration) {
        let Ok(g) = self.shared.state.lock() else {
            return;
        };
        let _ = self
            .shared
            .cv
            .wait_timeout_while(g, wait, |s| s.taken < n && !s.stop);
    }

    /// Whether an image failed to show (timed out) since the last report, and reports it
    /// (clears it): the present that asks tells the app (gfx-v3: a Vulkan present returns
    /// `VK_ERROR_OUT_OF_DATE_KHR` then, not success). At most one report per
    /// [`FAULT_EVERY`]: a fault meanwhile stays pending until then.
    pub fn take_fault(&self) -> bool {
        self.take_fault_at(Instant::now())
    }

    /// [`Self::take_fault`] at time `now` (tests).
    pub fn take_fault_at(&self, now: Instant) -> bool {
        let Ok(mut g) = self.shared.state.lock() else {
            return false;
        };
        if !g.fault
            || g.reported
                .is_some_and(|t| now.saturating_duration_since(t) < FAULT_EVERY)
        {
            return false;
        }
        g.fault = false;
        g.reported = Some(now);
        true
    }

    /// HDR1: the layer refused `space` (no drawable at once, twice, right after the feed set
    /// it): the layer is back to SDR and producers show SDR images in that space from now on.
    /// A change to the other HDR space is tried again.
    pub fn hdr_refused(&self, space: Space) -> bool {
        space != Space::Sdr
            && self
                .shared
                .hdr_refused
                .load(std::sync::atomic::Ordering::Relaxed)
                == space.wire()
    }

    /// The number of the last image posted.
    /// After each present, the feed thread flushes its implicit Core Animation transaction (a
    /// layer in a remote context, PR1: nothing else commits it in a process without a run loop).
    pub fn set_flush(&self, on: bool) {
        self.shared
            .flush
            .store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// Presents into this feed copy their image in order on the executor's own queue instead of
    /// the layer copy queue (`VMMATE_LAYER_COPY_QUEUE`). The copy queue lets the app's fences
    /// complete one copy earlier, but every later executor command buffer waits for its copy, so
    /// a GPU-bound frame cannot start before the previous frame and its copy finished (T79-PR1:
    /// PR1's in-process layers, about 2 % on Spaceship). The in-order copy keeps frames
    /// overlapping, as the frame path's FQ1 snapshot does.
    pub fn set_copy_in_order(&self, on: bool) {
        self.shared
            .in_order
            .store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// [`LayerFeed::set_copy_in_order`].
    pub fn copies_in_order(&self) -> bool {
        self.shared
            .in_order
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Present feedback since the feed started: drawables shown, never shown, and the rest of
    /// [`vmmate_gpucmd::dispstats::Delta`] (None with `VMMATE_PRESENT_FEEDBACK=0`, or for a frame
    /// feed).
    pub fn display_totals(&self) -> Option<vmmate_gpucmd::dispstats::Delta> {
        self.shared
            .feedback
            .as_ref()
            .and_then(|f| f.lock().ok().map(|s| s.totals()))
    }

    /// The present-feedback state, weakly (tests: each pending presented handler holds a strong
    /// reference until its block is released).
    pub fn display_stats_weak(&self) -> Option<std::sync::Weak<Mutex<DisplayStats>>> {
        self.shared.feedback.as_ref().map(Arc::downgrade)
    }

    pub fn posted(&self) -> u64 {
        self.shared.state.lock().map_or(0, |g| g.posted)
    }

    /// The number of the last image the thread took.
    pub fn taken(&self) -> u64 {
        self.shared.state.lock().map_or(0, |g| g.taken)
    }

    /// The newest posted image (tests).
    pub fn last_image(&self) -> Option<Arc<Texture>> {
        self.shared.state.lock().ok()?.last.clone()
    }

    /// The newest posted image once its copy completed (tests; None: none posted, or the
    /// copy did not complete within `wait`).
    pub fn last_image_ready(&self, wait: Duration) -> Option<Arc<Texture>> {
        let (tex, ready, value) = {
            let g = self.shared.state.lock().ok()?;
            let last = g.last.clone()?;
            match &g.last_ready {
                Some((t, e, v)) if Arc::ptr_eq(t, &last) => (last, e.retained(), *v),
                _ => {
                    let s = g.slots.iter().find(|s| Arc::ptr_eq(&s.tex, &last))?;
                    (last, s.ready.retained(), s.written)
                }
            }
        };
        ready.wait(value, wait).then_some(tex)
    }

    /// Generated images this feed showed (performance mode interp).
    pub fn generated(&self) -> u64 {
        self.shared
            .generated
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Generated images this feed did not show (a timeout, a failure).
    pub fn gen_skipped(&self) -> u64 {
        self.shared
            .gen_skipped
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Images drawn once more because macOS did not report them as shown
    /// (`VMMATE_PRESENT_REPEAT`).
    pub fn repeats(&self) -> u64 {
        self.shared
            .repeats
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Image slots allocated (tests).
    pub fn slots(&self) -> usize {
        self.shared.state.lock().map_or(0, |g| g.slots.len())
    }

    /// External slots holding a producer's texture (tests: retired ones whose texture was
    /// dropped are not counted).
    pub fn external_slots(&self) -> usize {
        self.shared.state.lock().map_or(0, |g| {
            g.slots
                .iter()
                .filter(|s| s.external && !(s.retired && is_placeholder(&g, s)))
                .count()
        })
    }

    /// Waits (at most `timeout`) until the feed no longer reads `tex`, an image posted with
    /// [`post_external`]: not posted, its last draw complete. True when idle (also when the
    /// feed never had it); false on a timeout (a stalled GPU, or a window that gets no
    /// drawables while `tex` is posted).
    pub fn wait_external_idle(&self, tex: &Arc<Texture>, timeout: Duration) -> bool {
        let sh = &self.shared;
        let deadline = Instant::now() + timeout;
        let Ok(mut g) = sh.state.lock() else {
            return false;
        };
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Some((usage, target, idle)) = g
                .slots
                .iter()
                .find(|s| s.external && Arc::ptr_eq(&s.tex, tex))
                .map(|s| (s.usage, s.drawn, s.external_idle(sh.drawn.signaled_value())))
            else {
                return true;
            };
            if g.stop || idle {
                return true;
            }
            if left.is_zero() {
                return false;
            }
            if matches!(usage, Use::Posted | Use::Writing) {
                // taken (or replaced) under the lock: the thread notifies
                g = match sh.cv.wait_timeout(g, left) {
                    Ok((g, _)) => g,
                    Err(_) => return false,
                };
                continue;
            }
            drop(g);
            sh.drawn.wait(target, left);
            g = match sh.state.lock() {
                Ok(g) => g,
                Err(_) => return false,
            };
        }
    }

    /// Where the feed is with `tex`, an image posted with [`post_external`], without waiting:
    /// [`ExternalUse::Idle`] also when the feed never had it.
    pub fn external_use(&self, tex: &Arc<Texture>) -> ExternalUse {
        let sh = &self.shared;
        let Ok(g) = sh.state.lock() else {
            return ExternalUse::Posted;
        };
        if g.stop {
            return ExternalUse::Idle;
        }
        // every slot of it (a retired one may still be drawn)
        let drawn = sh.drawn.signaled_value();
        let mut last = 0;
        for s in g
            .slots
            .iter()
            .filter(|s| s.external && Arc::ptr_eq(&s.tex, tex))
        {
            if matches!(s.usage, Use::Posted | Use::Writing) {
                return ExternalUse::Posted;
            }
            if !s.external_idle(drawn) {
                last = last.max(s.drawn);
            }
        }
        if last == 0 {
            ExternalUse::Idle
        } else {
            ExternalUse::Drawing(sh.drawn.retained(), last)
        }
    }

    /// The producer of `tex` (posted with [`post_external`]) let go of it: the feed drops
    /// its reference once it no longer reads it (the slot is reused by a later image).
    pub fn retire_external(&self, tex: &Arc<Texture>) {
        let Ok(mut g) = self.shared.state.lock() else {
            return;
        };
        if let Some(s) = g
            .slots
            .iter_mut()
            .find(|s| s.external && !s.retired && Arc::ptr_eq(&s.tex, tex))
        {
            s.retired = true;
        }
        self.shared.sweep(&mut g);
    }

    /// An in-CB present of `tex` (docs/designs/present-incb.md): the parked spare drawable when
    /// it fits the image (size, format, colour state), the thread's last draw completed (an in-CB
    /// present never overtakes a draw on the feed's queue) and the feed takes images. The image
    /// is posted and taken at once (an untaken image is replaced); the caller draws it into the
    /// drawable in its own command buffer, presents it there and reports the commit
    /// ([`Self::in_cb_committed`]). Never blocks. Every call, also one that finds no spare, asks
    /// the thread for the next spare.
    pub(crate) fn take_spare(&self, tex: &Arc<Texture>) -> Option<InCb> {
        let sh = &self.shared;
        if !sh.layer {
            return None;
        }
        let key = in_cb_key(tex);
        let mut g = sh.state.lock().ok()?;
        g.want_spare = true;
        let fits = g.spare.as_ref().is_some_and(|s| {
            s.size == (tex.width(), tex.height())
                && s.key == key
                && s.drawable.pixel_format_raw() == key.format as usize
        });
        // A spare is parked only at the top of the thread's loop, after its last draw was
        // committed, and a draw of the thread's takes the spare: while a draw is taken and not yet
        // committed there is no spare, so `committed` covers every draw that could overtake.
        if g.stop || g.hold || !fits || sh.drawn.signaled_value() < g.committed {
            drop(g);
            sh.cv.notify_all();
            return None;
        }
        let spare = g.spare.take()?;
        if let Some((old, _)) = g.frame.take() {
            g.slots[old].usage = Use::Free; // replaced before the thread took it
        }
        g.posted += 1;
        let n = g.posted;
        g.taken = n;
        g.posted_at = Some(Instant::now());
        let posted_ns = if sh.feedback.is_some() {
            host_now_ns()
        } else {
            0
        };
        g.posted_ns = posted_ns;
        g.last = Some(tex.clone());
        g.last_ready = None;
        g.spare_for = Some((tex.width(), tex.height(), key));
        let capture = g.capture;
        drop(g);
        sh.cv.notify_all();
        Some(InCb {
            drawable: spare.drawable,
            format: key.format,
            n,
            capture,
            posted_ns,
        })
    }

    /// The layer's `CAMetalLayer.residencySet` (macOS 26+, PQ1 H3), None for frame feeds or
    /// where unavailable.
    pub(crate) fn layer_residency_set(&self) -> Option<vmmate_metal::ResidencySet> {
        self.shared
            .metal_layer
            .as_ref()
            .and_then(|l| l.residency_set())
    }

    /// The present feedback handler of an in-CB present (attached before its present is encoded).
    pub(crate) fn in_cb_feedback(&self, take: &InCb) {
        self.in_cb_feedback_drawable(take.posted_ns, &take.drawable);
    }

    /// [`Self::in_cb_feedback`] with `posted_ns` and `drawable` passed separately (PQ1: the
    /// drawable is moved into commit feedback keepalive before `present`).
    pub(crate) fn in_cb_feedback_drawable(
        &self,
        posted_ns: u64,
        drawable: &vmmate_metal::Drawable,
    ) {
        if let Some(f) = &self.shared.feedback {
            let f = f.clone();
            drawable.on_presented(Box::new(move |at| {
                if let Ok(mut s) = f.lock() {
                    s.on_presented(posted_ns, Some(secs_to_ns(at)).filter(|&t| t != 0));
                }
            }));
        }
    }

    /// The in-CB present `take` of `tex` was committed in a buffer that signals `done` when
    /// complete (`capture`: the test capture drawn in it).
    pub(crate) fn in_cb_committed(
        &self,
        take: &InCb,
        tex: &Arc<Texture>,
        capture: Option<Arc<Texture>>,
        done: (&SharedEvent, u64),
    ) {
        self.in_cb_committed_n(take.n, tex, capture, done);
    }

    /// [`Self::in_cb_committed`] with the image number `n` passed directly (PQ1).
    pub(crate) fn in_cb_committed_n(
        &self,
        n: u64,
        tex: &Arc<Texture>,
        capture: Option<Arc<Texture>>,
        done: (&SharedEvent, u64),
    ) {
        let Ok(mut g) = self.shared.state.lock() else {
            return;
        };
        if g.last.as_ref().is_some_and(|l| Arc::ptr_eq(l, tex)) {
            g.last_ready = Some((tex.clone(), done.0.retained(), done.1));
        }
        if let Some(t) = capture {
            g.captured = Some((n, t, done.0.retained(), done.1));
        }
        g.incb_done = Some((done.0.retained(), done.1));
    }

    /// Whether the layer is a remote context's root whose implicit transactions are flushed
    /// after each present ([`Self::set_flush`]).
    pub(crate) fn flushes(&self) -> bool {
        self.shared.flush.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The draws the feed's thread numbered (tests: in-CB presents take none).
    pub fn draws(&self) -> u64 {
        self.shared.state.lock().map_or(0, |g| g.draws)
    }

    /// Tests: waits (at most `wait`) until the thread parked a spare drawable; whether it did.
    pub fn wait_spare(&self, wait: Duration) -> bool {
        let Ok(g) = self.shared.state.lock() else {
            return false;
        };
        self.shared
            .cv
            .wait_timeout_while(g, wait, |s| s.spare.is_none() && !s.stop)
            .is_ok_and(|(g, _)| g.spare.is_some())
    }

    /// Tests: from now on every draw is also drawn into a texture of the feed's own
    /// ([`Self::captured`]), in the same command buffer as the drawable's, so a test sees what
    /// the window was shown.
    pub fn capture_draws(&self, on: bool) {
        if let Ok(mut g) = self.shared.state.lock() {
            g.capture = on;
        }
    }

    /// Tests: while `on`, the layer feed's thread takes no posted image (as when the window
    /// gets no drawables), so a test sees images stay posted.
    pub fn hold_takes(&self, on: bool) {
        if let Ok(mut g) = self.shared.state.lock() {
            g.hold = on;
        }
        self.shared.cv.notify_all();
    }

    /// Tests: the image number and capture of the last draw ([`Self::capture_draws`]) once
    /// that draw completed (None: none yet, or not complete within `wait`).
    pub fn captured(&self, wait: Duration) -> Option<(u64, Arc<Texture>)> {
        let (n, tex, done, value) = {
            let g = self.shared.state.lock().ok()?;
            let (n, tex, done, value) = g.captured.as_ref()?;
            (*n, tex.clone(), done.retained(), *value)
        };
        done.wait(value, wait).then_some((n, tex))
    }
}

/// [`LayerFeed::external_use`]'s answer.
pub enum ExternalUse {
    /// Not posted, its last draw complete: the producer may write it.
    Idle,
    /// Its last draw is committed or about to be: complete once the feed's event reaches the
    /// value (a producer's GPU work waits for that before it writes the image).
    Drawing(SharedEvent, u64),
    /// Posted and not yet taken (or the feed is poisoned): its draw is not numbered yet.
    Posted,
}

fn is_placeholder(g: &State, s: &Slot) -> bool {
    g.placeholder
        .as_ref()
        .is_some_and(|p| Arc::ptr_eq(p, &s.tex))
}

/// Posts `tex`, an image the producer owns, as the feed's newest image without copying it
/// (see the module documentation): the feed draws `tex` itself, upside down when `flip_y`.
/// Whatever wrote `tex` must be ordered before the feed's reads by now (OpenGL: flushed).
/// The producer writes `tex` again only after [`LayerFeed::wait_external_idle`], and retires
/// it ([`LayerFeed::retire_external`]) when it lets go of it. Returns the image's number and,
/// for `sync_interval` > 0, the wait for the image before it (as [`post`]). Err: a frame
/// feed, or every external slot in use.
pub fn post_external(
    feed: &Arc<LayerFeed>,
    tex: &Arc<Texture>,
    flip_y: bool,
    sync_interval: u32,
) -> Result<(u64, FeedWait), String> {
    post_external_ready(feed, tex, flip_y, sync_interval, None)
}

/// [`post_external`] of an image the GPU is still writing: the feed draws `tex` once `ready`
/// reached its value (a producer's own event, signalled after the commands that write `tex`;
/// the executor's zero-copy presents, VMMATE_PRESENT_ZEROCOPY). The draw waits for it on the
/// CPU, bounded, as for a copied image.
pub fn post_external_after(
    feed: &Arc<LayerFeed>,
    tex: &Arc<Texture>,
    sync_interval: u32,
    ready: (&SharedEvent, u64),
) -> Result<(u64, FeedWait), String> {
    post_external_ready(feed, tex, false, sync_interval, Some(ready))
}

fn post_external_ready(
    feed: &Arc<LayerFeed>,
    tex: &Arc<Texture>,
    flip_y: bool,
    sync_interval: u32,
    after: Option<(&SharedEvent, u64)>,
) -> Result<(u64, FeedWait), String> {
    let sh = &feed.shared;
    if !sh.layer {
        return Err("external slot: not a layer feed".into());
    }
    let mut g = sh.state.lock().map_err(|_| "layer feed poisoned")?;
    sh.sweep(&mut g);
    let drawn = sh.drawn.signaled_value();
    let i = if let Some(i) = g
        .slots
        .iter()
        .position(|s| s.external && !s.retired && Arc::ptr_eq(&s.tex, tex))
    {
        i
    } else if let Some(i) = g
        .slots
        .iter()
        .position(|s| s.external && s.retired && s.usage == Use::Free && s.external_idle(drawn))
    {
        let s = &mut g.slots[i];
        (s.tex, s.retired) = (tex.clone(), false);
        i
    } else if g.slots.iter().filter(|s| s.external).count() < MAX_EXTERNAL {
        let ready = sh.device.new_shared_event()?;
        g.slots.push(Slot {
            tex: tex.clone(),
            ready,
            written: 0,
            drawn: 0,
            usage: Use::Free,
            linear: true,
            external: true,
            flip_y,
            hdr: Output::default(),
            retired: false,
            depth: None,
            depth_on: None,
            foreign_ready: false,
            failed: None,
        });
        g.slots.len() - 1
    } else {
        return Err("layer feed: every external slot in use".into());
    };
    let s = &mut g.slots[i];
    match after {
        Some((event, value)) => {
            (s.ready, s.written, s.foreign_ready) = (event.retained(), value, true);
        }
        None => {
            // no copy to wait for: the thread's ready check passes at once (the slot's own
            // event: an earlier post may have left a producer's event there)
            if s.foreign_ready {
                (s.ready, s.written, s.foreign_ready) = (sh.device.new_shared_event()?, 0, false);
            }
            s.written += 1;
            s.ready.signal(s.written);
        }
    }
    s.flip_y = flip_y;
    s.linear = true;
    s.hdr = Output::default();
    s.depth_on = None;
    s.failed = None;
    if let Some((old, _)) = g.frame.take() {
        g.slots[old].usage = Use::Free; // replaced before the thread took it
    }
    g.slots[i].usage = Use::Posted;
    g.posted += 1;
    let n = g.posted;
    g.frame = Some((i, n));
    g.last = Some(tex.clone());
    g.last_ready = None;
    drop(g);
    sh.cv.notify_all();
    let wait = if sync_interval > 0 && n > 1 {
        FeedWait(Some((feed.clone(), n - 1)))
    } else {
        FeedWait::none()
    };
    Ok((n, wait))
}

impl Drop for LayerFeed {
    fn drop(&mut self) {
        if let Ok(mut g) = self.shared.state.lock() {
            g.stop = true;
            g.frame = None;
        }
        self.shared.cv.notify_all();
    }
}

impl FeedWrite {
    /// The slot's texture: the copy's destination.
    pub fn texture(&self) -> &Arc<Texture> {
        &self.tex
    }

    /// Whether a float image holds linear light (scRGB, as DXGI reads FP16 swap chains and
    /// Vulkan's `VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT`; the default), sRGB-encoded when
    /// shown, or sRGB-encoded values already (Vulkan's `VK_COLOR_SPACE_SRGB_NONLINEAR_KHR`),
    /// shown as they are. Only float formats look at it.
    pub fn set_linear(&mut self, linear: bool) {
        self.linear = linear;
    }

    /// The slot's depth texture for a depth image of `format` and the image's size (made or
    /// remade as needed): the producer copies the frame's depth into it before
    /// [`Self::signal_in`], and the post carries it (`reversed`: near at 1). Performance mode
    /// interp with `VMMATE_PERFMODE_DEPTH=auto` only (B4).
    pub fn depth_target(
        &mut self,
        format: PixelFormat,
        reversed: bool,
    ) -> Result<Arc<Texture>, String> {
        let (w, h) = (self.tex.width(), self.tex.height());
        let mut g = self
            .shared
            .state
            .lock()
            .map_err(|_| "layer feed poisoned")?;
        let s = &mut g.slots[self.slot];
        let t = match &s.depth {
            Some(t) if (t.width(), t.height(), t.format()) == (w, h, format) => t.clone(),
            _ => {
                let t = Arc::new(new_slot_texture(&self.shared.device, format, w, h)?);
                s.depth = Some(t.clone());
                t
            }
        };
        self.depth = Some(reversed);
        Ok(t)
    }

    /// HDR1: the image is encoded as `hdr` says (a DXGI swap chain's colour space and
    /// metadata); SDR, the default, is today's drawing.
    pub fn set_hdr(&mut self, hdr: Output) {
        self.hdr = hdr;
    }

    /// Encodes the slot's ready signal (after the copy, in the command buffer it is in).
    pub fn signal_in(&self, cb: &mut vmmate_metal::CommandBuffer) {
        cb.encode_signal(&self.ready, self.value);
        self.encoded.set(true);
        *self.failed.borrow_mut() = cb.failed();
    }

    /// Posts the image (its copy and [`Self::signal_in`] committed); returns its number.
    pub fn post(mut self) -> u64 {
        self.posted = true;
        let Ok(mut g) = self.shared.state.lock() else {
            return 0;
        };
        if let Some((old, _)) = g.frame.take() {
            g.slots[old].usage = Use::Free; // replaced before the thread took it
        }
        g.slots[self.slot].usage = Use::Posted;
        g.slots[self.slot].linear = self.linear;
        g.slots[self.slot].hdr = self.hdr;
        g.slots[self.slot].depth_on = self.depth;
        g.slots[self.slot].failed = self.failed.borrow_mut().take();
        g.posted += 1;
        let n = g.posted;
        g.frame = Some((self.slot, n));
        g.posted_at = Some(Instant::now());
        if self.shared.feedback.is_some() {
            g.posted_ns = host_now_ns();
        }
        g.last = Some(self.tex.clone());
        g.last_ready = None;
        drop(g);
        self.shared.cv.notify_all();
        n
    }
}

impl Drop for FeedWrite {
    fn drop(&mut self) {
        if self.posted {
            return;
        }
        // Not posted (a failure on the way): the slot is free again. Once the copy and its
        // signal are encoded (the command buffer is or will be committed) only the GPU says
        // when the copy is done: the slot is reused after that (`begin`'s ready check).
        if !self.encoded.get() {
            self.ready.signal(self.value);
        }
        if let Ok(mut g) = self.shared.state.lock() {
            g.slots[self.slot].usage = Use::Free;
        }
    }
}

/// Whether a slot's image is drawn into an sRGB drawable: sRGB images (their bytes stay
/// what the app stored) and float images of linear light (`frame_conversion`: encoded on
/// the way); sRGB-encoded float images go as they are.
fn srgb_drawable(s: &Slot) -> bool {
    srgb_image(s.tex.format(), s.linear)
}

/// [`srgb_drawable`] for an image of format `f` (`linear`: [`FeedWrite::set_linear`]).
fn srgb_image(f: PixelFormat, linear: bool) -> bool {
    use vmmate_metal::PixelFormat as P;
    matches!(f, P::Bgra8UnormSrgb | P::Rgba8UnormSrgb)
        || matches!(
            crate::present::frame_conversion(f, linear),
            Ok(Some(P::Bgra8UnormSrgb))
        )
}

/// HDR1: what a slot's image is drawn into: the drawable format and the layer's colour state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DrawKey {
    pub(crate) format: PixelFormat,
    pub(crate) color: LayerColor,
}

/// The drawable for an image of `format` encoded as `hdr` (`srgb`: [`srgb_drawable`]'s answer
/// for it): PQ in 10-bit images goes to a BGR10A2 drawable in the PQ colour space, scRGB in
/// half floats to an RGBA16F drawable in extended linear sRGB, unless the layer refused HDR;
/// everything else as before (BGRA8, sRGB or not).
pub(crate) fn draw_key(format: PixelFormat, hdr: Output, srgb: bool, refused: bool) -> DrawKey {
    use vmmate_metal::PixelFormat as P;
    match (hdr.space, format) {
        (Space::Pq, P::Rgb10a2Unorm) if !refused => DrawKey {
            format: P::Bgr10a2Unorm,
            color: LayerColor::Pq,
        },
        (Space::ScRgb, P::Rgba16Float) if !refused => DrawKey {
            format: P::Rgba16Float,
            color: LayerColor::ExtendedLinearSrgb,
        },
        _ => DrawKey {
            format: if srgb {
                P::Bgra8UnormSrgb
            } else {
                P::Bgra8Unorm
            },
            color: LayerColor::Sdr,
        },
    }
}

/// `refused`: the space the layer refused (the feed's `hdr_refused`, [`Space::wire`]; 0: none).
fn slot_key(s: &Slot, refused: u32) -> DrawKey {
    let refused = s.hdr.space != Space::Sdr && s.hdr.space.wire() == refused;
    draw_key(s.tex.format(), s.hdr, srgb_drawable(s), refused)
}

/// A nil drawable that came back faster than this is the layer refusing its properties; a
/// slower one is the 1 s wait for a free drawable (an occluded window, a sleeping display).
const REFUSED_WITHIN: Duration = Duration::from_millis(100);

/// `VMMATE_HDR_META=0`: HDR layers get no EDRMetadata (values clamp at the live headroom
/// instead of being tone mapped by the system; the A/B's double tone mapping check).
fn edr_metadata_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| vmmate_brand::var("VMMATE_HDR_META").map_or(true, |v| v != "0"))
}

/// The `EDRMetadata` for a layer showing `hdr`: the swap chain's HDR10 metadata as SEI bytes
/// (system defaults for what it did not give, and for values out of range: the producer is
/// untrusted, [`vmmate_gpucmd::hdr::Hdr10::valid`]); float values of 1.0 are scRGB's 80 nits.
pub(crate) fn edr_metadata(hdr: &Output) -> EdrMetadata {
    let meta = hdr.meta.filter(vmmate_gpucmd::hdr::Hdr10::valid);
    EdrMetadata {
        display: meta.and_then(|m| m.sei_mdcv()),
        content: meta.and_then(|m| m.sei_clli()),
        optical_output_scale: match hdr.space {
            Space::ScRgb => vmmate_gpucmd::hdr::SCRGB_NITS,
            _ => vmmate_gpucmd::hdr::PQ_MAX_NITS,
        },
    }
}

/// How long a change of metadata alone waits after the last one (titles that set MaxFALL
/// every frame would make a new CAEDRMetadata each time).
const META_EVERY: Duration = Duration::from_secs(1);

/// The colour state the feed thread last gave its layer, and when its metadata last changed.
struct LayerState {
    color: LayerColor,
    meta: Option<vmmate_gpucmd::hdr::Hdr10>,
    meta_at: Option<Instant>,
    /// No drawable came since the last change to an HDR state: (changed, nil drawables since).
    unproven: Option<u32>,
}

impl LayerState {
    /// A new feed's layer: as winemac or the presenter made it (SDR, no colour space).
    fn new() -> LayerState {
        LayerState {
            color: LayerColor::Sdr,
            meta: None,
            meta_at: None,
            unproven: None,
        }
    }

    /// Gives `layer` the colour state `key` and `hdr` call for, if it differs from the last one
    /// (a metadata-only change at most once per [`META_EVERY`]). SDR keys never touch a layer
    /// that was never HDR: with the switch off nothing is set.
    fn apply(&mut self, layer: &MetalLayer, key: DrawKey, hdr: &Output, now: Instant) {
        let meta = if key.color == LayerColor::Sdr || !edr_metadata_on() {
            None
        } else {
            hdr.meta.filter(vmmate_gpucmd::hdr::Hdr10::valid)
        };
        if key.color == self.color && meta == self.meta {
            return;
        }
        if key.color == self.color && self.meta_at.is_some_and(|t| now - t < META_EVERY) {
            return;
        }
        let m = (key.color != LayerColor::Sdr && edr_metadata_on()).then(|| edr_metadata(hdr));
        layer.set_color(key.color, m.as_ref());
        if key.color != self.color {
            self.unproven = (key.color != LayerColor::Sdr).then_some(0);
            eprintln!(
                "hdr: layer {:?} drawable {:?} metadata {}",
                key.color,
                key.format,
                if m.is_some() {
                    meta.map_or("system defaults", |_| "the swap chain's")
                } else {
                    "none"
                }
            );
        }
        (self.color, self.meta, self.meta_at) = (key.color, meta, Some(now));
    }

    /// The layer back to SDR when the feed stops after having shown HDR (a later feed on the
    /// same layer starts from a new layer's state).
    fn reset(&mut self, layer: &MetalLayer) {
        if self.color != LayerColor::Sdr {
            layer.set_color(LayerColor::Sdr, None);
            *self = LayerState::new();
        }
    }
}

fn new_slot_texture(
    device: &Device,
    format: PixelFormat,
    width: u32,
    height: u32,
) -> Result<Texture, String> {
    device.new_texture(&vmmate_metal::TextureDesc {
        ty: vmmate_metal::TextureType::D2,
        format,
        width,
        height,
        depth: 1,
        levels: 1,
        slices: 1,
        samples: 1,
        usage: vmmate_metal::TextureUsage::SHADER_READ,
        storage: vmmate_metal::StorageMode::Private,
        cpu_optimized: false,
    })
}

impl Shared {
    /// Drops the textures of retired external slots the feed no longer reads (they keep a
    /// 1 x 1 placeholder until a new image reuses the slot).
    fn sweep(&self, g: &mut State) {
        let drawn = self.drawn.signaled_value();
        let done =
            |s: &Slot| s.external && s.retired && s.usage == Use::Free && s.external_idle(drawn);
        if !g.slots.iter().any(|s| done(s) && !is_placeholder(g, s)) {
            return;
        }
        if g.placeholder.is_none() {
            match new_slot_texture(&self.device, vmmate_metal::PixelFormat::Bgra8Unorm, 1, 1) {
                Ok(t) => g.placeholder = Some(Arc::new(t)),
                Err(_) => return,
            }
        }
        let Some(p) = g.placeholder.clone() else {
            return;
        };
        for s in g.slots.iter_mut().filter(|s| done(s)) {
            s.tex = p.clone();
        }
        if g.last
            .as_ref()
            .is_some_and(|l| !g.slots.iter().any(|s| Arc::ptr_eq(&s.tex, l)))
        {
            g.last = None;
        }
    }

    /// The frame feed's thread ([`LayerFeed::frame`]): the newest posted image, at most one
    /// per refresh, once its copy completed, into the frame; the slot's draw number is
    /// signalled (from the CPU) once the frame's copy is done.
    fn run_frame(&self, mut out: Box<dyn FrameOut>) {
        let mut shown = 0u64;
        let mut stage = crate::fgstage::Stage::new(&self.device);
        loop {
            {
                let Ok(mut g) = self.state.lock() else { return };
                loop {
                    if g.stop {
                        return;
                    }
                    if g.frame.is_some_and(|(_, n)| n > shown) {
                        break;
                    }
                    g = match self.cv.wait(g) {
                        Ok(g) => g,
                        Err(_) => return,
                    };
                }
            }
            out.wait_due();
            let failed;
            let (i, tex, linear, ready, value, before, draw, posted_at, depth) = {
                let Ok(mut g) = self.state.lock() else { return };
                if g.stop {
                    return;
                }
                let Some((i, n)) = g.frame.take() else {
                    continue;
                };
                let posted_at = g.posted_at.unwrap_or_else(Instant::now);
                for s in g.slots.iter_mut().filter(|s| s.usage == Use::Drawing) {
                    s.usage = Use::Free; // its draw is numbered; producers check it
                }
                g.draws += 1;
                let draw = g.draws;
                g.taken = n;
                shown = n;
                let s = &mut g.slots[i];
                s.usage = Use::Drawing;
                let before = s.drawn;
                s.drawn = draw;
                failed = s.failed.clone();
                (
                    i,
                    s.tex.clone(),
                    s.linear,
                    s.ready.retained(),
                    s.written,
                    before,
                    draw,
                    posted_at,
                    slot_depth(s),
                )
            };
            self.cv.notify_all();
            if !ready.wait(value, READY_WAIT) || failed.as_ref().is_some_and(|f| f.get()) {
                // a copy that never completed or was dropped: not shown, the
                // slot's draw stays the earlier one
                if let Ok(mut g) = self.state.lock() {
                    g.slots[i].drawn = before;
                    g.fault = true;
                }
                continue;
            }
            // performance mode interp: an image between the previous real one and this one,
            // shown a refresh before it (docs/designs/perfmode.md section 3)
            let d = depth.as_ref().map(|(t, r)| (&**t, *r));
            if let Some(p) = stage.before(&tex, d, posted_at, out.refresh_ns(), &self.gen_skipped) {
                if out.show(&p.mid, linear).is_ok() && out.shown() {
                    self.generated
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    crate::interp::count_generated(p.made);
                } else {
                    self.gen_skipped
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    crate::interp::count_gen_skipped();
                }
                out.wait_due();
            }
            if out.show(&tex, linear).is_err()
                && let Ok(mut g) = self.state.lock()
            {
                g.fault = true;
            }
            // One draw at a time, waited for by `show`: draws complete in order, so the CPU
            // signal keeps the promise the GPU's signal keeps for a layer's feed.
            self.drawn.signal(draw);
            self.keep_prev(&mut stage, i, tex, posted_at);
        }
    }

    /// Tests ([`LayerFeed::capture_draws`]): draws `tex` once more, into the feed's capture
    /// texture (the drawable's size and format), and records it as draw `draw` of image `n`.
    fn capture_draw(
        &self,
        cb: &mut vmmate_metal::CommandBuffer,
        pipeline: &vmmate_metal::RenderPipeline,
        tex: &Arc<Texture>,
        (n, draw): (u64, u64),
        format: PixelFormat,
    ) {
        if let Some(t) = capture_into(&self.device, cb, pipeline, tex, format)
            && let Ok(mut g) = self.state.lock()
        {
            g.captured = Some((n, t, self.drawn.retained(), draw));
        }
    }
}

/// Tests ([`LayerFeed::capture_draws`]): `tex` drawn with `pipeline` into a new texture of
/// `format` in `cb`, as into the drawable.
pub(crate) fn capture_into(
    device: &Device,
    cb: &mut vmmate_metal::CommandBuffer,
    pipeline: &vmmate_metal::RenderPipeline,
    tex: &Arc<Texture>,
    format: PixelFormat,
) -> Option<Arc<Texture>> {
    let (w, h) = (tex.width(), tex.height());
    let Ok(t) = device.new_texture(&vmmate_metal::TextureDesc {
        ty: vmmate_metal::TextureType::D2,
        format,
        width: w,
        height: h,
        depth: 1,
        levels: 1,
        slices: 1,
        samples: 1,
        usage: vmmate_metal::TextureUsage::RENDER_TARGET | vmmate_metal::TextureUsage::SHADER_READ,
        storage: vmmate_metal::StorageMode::Private,
        cpu_optimized: false,
    }) else {
        return None;
    };
    let t = Arc::new(t);
    let colors = [Some(vmmate_metal::ColorTarget {
        texture: &t,
        load: vmmate_metal::Load::DontCare,
        layers: vmmate_metal::Layers::SINGLE,
    })];
    let enc = cb.render_pass(&vmmate_metal::RenderPass::colors(&colors));
    enc.set_pipeline(pipeline);
    enc.set_fragment_texture(0, tex);
    enc.draw(vmmate_metal::Primitive::Triangle, 0, 3, 1, 0);
    Some(t)
}

/// Inputs to [`repeat_action`]: whether a remote-context layer feed's last draw should be
/// repeated, waited on, or dropped.
#[derive(Clone, Copy, Debug)]
struct RepeatCheck {
    /// Image number of the draw.
    n: u64,
    /// Newest image number posted to the feed (`State::posted`).
    posted: u64,
    /// Newest image number macOS reported as shown (`presentedTime != 0`).
    presented: u64,
    /// Newest image number already repeated (at most once per image).
    repeated: u64,
    /// Remote-context layer flushing implicit transactions (`Shared::flush`).
    flush: bool,
    /// External producer texture (`Slot::external`).
    external: bool,
    /// Frame generation ran for this draw (`gen_in.is_some()`).
    generated: bool,
    /// Present feedback and `VMMATE_PRESENT_REPEAT` both on.
    enabled: bool,
    /// Time elapsed since the GPU finished the draw.
    elapsed: Duration,
}

/// [`repeat_action`]'s answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RepeatAction {
    /// Ineligible, already shown, superseded by a newer post, or already repeated.
    Drop,
    /// Eligible and not yet shown: wait at most this long until [`REPEAT_AFTER`].
    Wait(Duration),
    /// [`REPEAT_AFTER`] elapsed without a shown report: draw the image once more.
    Repeat,
}

/// Whether a remote-context layer feed should repeat its last draw (at most once per image,
/// when macOS has not reported it shown within [`REPEAT_AFTER`] and no newer image arrived).
fn repeat_action(c: RepeatCheck) -> RepeatAction {
    if !c.enabled
        || !c.flush
        || c.external
        || c.generated
        || c.n == 0
        || c.posted != c.n
        || c.presented >= c.n
        || c.repeated >= c.n
    {
        return RepeatAction::Drop;
    }
    match REPEAT_AFTER.checked_sub(c.elapsed) {
        Some(left) if !left.is_zero() => RepeatAction::Wait(left),
        _ => RepeatAction::Repeat,
    }
}

/// The last thread draw held for a possible one-shot repeat in [`Shared::run_layer`].
struct PendingRepeat {
    slot: usize,
    n: u64,
    tex: Arc<Texture>,
    at: Instant,
    /// The feed thread has seen the GPU finish the draw; `at` is from then, before that from the
    /// commit.
    gpu_done: bool,
}

impl Shared {
    fn run(&self, layer: &MetalLayer, queue: &vmmate_metal::Queue) {
        let mut color = LayerState::new();
        self.run_layer(layer, queue, &mut color);
        self.report_feedback(true);
        color.reset(layer);
    }

    fn run_layer(&self, layer: &MetalLayer, queue: &vmmate_metal::Queue, color: &mut LayerState) {
        use std::sync::atomic::Ordering::Relaxed;
        let mut pipelines = crate::present::LayerPipelines::default();
        let mut shown = 0u64;
        let mut stage = crate::fgstage::Stage::new(&self.device);
        // the last generated image's draw (its texture is written again only once it completed)
        let mut mid_draw = 0u64;
        // the image the last generated one was made for (a retake after a missing drawable shows
        // it without generating again)
        let mut gen_for = 0u64;
        // the newest image macOS reported as shown (presentedTime != 0), updated by presented
        // handlers without taking `state`
        let presented = (self.feedback.is_some() && present_repeat())
            .then(|| Arc::new(std::sync::atomic::AtomicU64::new(0)));
        // the last eligible draw waiting for a shown report, and the newest image already repeated
        let mut pending: Option<PendingRepeat> = None;
        let mut repeated = 0u64;
        if let Some(f) = &self.feedback
            && let Ok(mut s) = f.lock()
        {
            s.set_refresh(crate::fgstage::fallback_refresh_ns());
        }
        'feed: loop {
            self.report_feedback(false);
            // the next image to show, or a spare drawable to take (in-CB presents)
            let (w, h, key, hdr) = {
                let Ok(mut g) = self.state.lock() else { return };
                let mut feedback_at = None;
                loop {
                    if g.stop {
                        return;
                    }
                    if let Some((i, n)) = g.frame
                        && n > shown
                        && !g.hold
                    {
                        let s = &g.slots[i];
                        let key = slot_key(s, self.hdr_refused.load(Relaxed));
                        break (s.tex.width(), s.tex.height(), key, s.hdr);
                    }
                    if g.want_spare
                        && g.spare.is_none()
                        && !g.hold
                        && let Some((w, h, key)) = g.spare_for
                    {
                        g.want_spare = false;
                        drop(g);
                        layer.set_pixel_format(key.format);
                        layer.set_drawable_size(w, h);
                        color.apply(layer, key, &Output::default(), Instant::now());
                        let drawable = layer.next_drawable();
                        if self.flush.load(Relaxed) {
                            vmmate_metal::remote::flush_transactions();
                        }
                        g = match self.state.lock() {
                            Ok(g) => g,
                            Err(_) => return,
                        };
                        if let Some(drawable) = drawable
                            && g.spare.is_none()
                        {
                            g.spare = Some(Spare {
                                drawable,
                                size: (w, h),
                                key,
                            });
                            self.cv.notify_all();
                        }
                        continue 'feed;
                    }
                    if self.feedback.is_none() {
                        g = match self.cv.wait(g) {
                            Ok(g) => g,
                            Err(_) => return,
                        };
                        continue;
                    }
                    // a remote-context layer's last draw can stay unshown until another present:
                    // put it back once if macOS has not reported it shown within REPEAT_AFTER
                    let now = Instant::now();
                    // the wait counts from the GPU's end of the draw
                    let mut hung = false;
                    if let Some(p) = pending.as_mut()
                        && !p.gpu_done
                    {
                        if self.drawn.signaled_value() >= g.committed {
                            p.gpu_done = true;
                            p.at = now;
                        } else if now.saturating_duration_since(p.at) >= READY_WAIT {
                            hung = true;
                        }
                    }
                    if hung {
                        pending = None;
                    }
                    let repeat_wait = match pending.as_ref().map(|p| {
                        let slot_external = g.slots.get(p.slot).is_none_or(|s| s.external);
                        repeat_action(RepeatCheck {
                            n: p.n,
                            posted: g.posted,
                            presented: presented.as_ref().map_or(0, |a| a.load(Relaxed)),
                            repeated,
                            flush: self.flush.load(Relaxed),
                            external: slot_external,
                            generated: false,
                            enabled: presented.is_some(),
                            elapsed: if p.gpu_done {
                                now.saturating_duration_since(p.at)
                            } else {
                                Duration::ZERO
                            },
                        })
                    }) {
                        None => None,
                        Some(RepeatAction::Drop) => {
                            pending = None;
                            None
                        }
                        Some(RepeatAction::Wait(left)) => {
                            if pending.as_ref().is_some_and(|p| !p.gpu_done) {
                                Some(left.min(GPU_POLL))
                            } else {
                                Some(left)
                            }
                        }
                        Some(RepeatAction::Repeat) => {
                            if let Some(p) = pending.take()
                                && !g.stop
                                && !g.hold
                                && g.frame.is_none()
                                && g.posted == p.n
                                && let Some(s) = g.slots.get_mut(p.slot)
                                && s.usage == Use::Drawing
                                && Arc::ptr_eq(&s.tex, &p.tex)
                            {
                                repeated = p.n;
                                s.usage = Use::Posted;
                                g.frame = Some((p.slot, p.n));
                                shown = p.n.saturating_sub(1);
                                let count = self.repeats.fetch_add(1, Relaxed) + 1;
                                if count <= 16 || count.is_power_of_two() {
                                    eprintln!(
                                        "vmmate-gpu: present repeat: image {} not reported as shown, drawn once more ({count} so far)",
                                        p.n
                                    );
                                }
                                continue;
                            }
                            None
                        }
                    };
                    // idle: what the display reported so far reaches the stats once FEEDBACK_IDLE
                    // elapses (a shorter wake for a pending repeat must not report early)
                    let feedback_at = *feedback_at.get_or_insert(now + FEEDBACK_IDLE);
                    let feedback_left = feedback_at.saturating_duration_since(now);
                    if feedback_left.is_zero() {
                        drop(g);
                        self.report_feedback(true);
                        continue 'feed;
                    }
                    let wait = repeat_wait.map_or(feedback_left, |r| r.min(feedback_left));
                    g = match self.cv.wait_timeout(g, wait) {
                        Ok((g, t))
                            if t.timed_out() && repeat_wait.is_none_or(|r| feedback_left <= r) =>
                        {
                            drop(g);
                            self.report_feedback(true);
                            continue 'feed;
                        }
                        Ok((g, _)) => g,
                        Err(_) => return,
                    };
                }
            };
            let format = key.format;
            layer.set_pixel_format(format);
            layer.set_drawable_size(w, h);
            color.apply(layer, key, &hdr, Instant::now());
            // A parked spare of this image's size and key, else the next drawable: blocks while
            // Core Animation holds all drawables (1 s timeout: None). An unfit spare goes first.
            let spare = self.state.lock().ok().and_then(|mut g| g.spare.take());
            let spare = spare
                .filter(|s| s.size == (w, h) && s.key == key)
                .map(|s| s.drawable);
            let asked = Instant::now();
            let Some(drawable) = spare.or_else(|| layer.next_drawable()) else {
                // HDR1: nil at once twice in a row right after an HDR state was set: the layer
                // refuses it (nil for an invalid property combination); SDR in that space from
                // now on. A timeout (all drawables held) proves nothing and starts the count over.
                if let Some(n) = color.unproven.as_mut() {
                    *n = if asked.elapsed() < REFUSED_WITHIN {
                        *n + 1
                    } else {
                        0
                    };
                    if *n >= 2
                        && self.hdr_refused.swap(hdr.space.wire(), Relaxed) != hdr.space.wire()
                    {
                        eprintln!("hdr: the layer gave no {format:?} drawable, showing SDR");
                    }
                }
                continue;
            };
            color.unproven = None;
            // The newest image now (more may have been posted meanwhile).
            let shown_before = shown;
            let posted_ns;
            let failed;
            let external;
            pending = None;
            let (i, n, tex, key_now, flip, ready, value, before, mut draw, capture, gen_in) = {
                let Ok(mut g) = self.state.lock() else { return };
                if g.stop {
                    return;
                }
                let Some((i, n)) = g.frame.take() else {
                    continue;
                };
                for s in g.slots.iter_mut().filter(|s| s.usage == Use::Drawing) {
                    s.usage = Use::Free; // its draw is numbered; producers check it
                }
                g.draws += 1;
                let draw = g.draws;
                g.taken = n;
                shown = n;
                let posted_at = g.posted_at.unwrap_or_else(Instant::now);
                posted_ns = g.posted_ns;
                let s = &mut g.slots[i];
                s.usage = Use::Drawing;
                let before = s.drawn;
                s.drawn = draw;
                let flip = s.flip_y;
                external = s.external;
                failed = s.failed.clone();
                let (tex, key_now, ready, written) = (
                    s.tex.clone(),
                    slot_key(s, self.hdr_refused.load(Relaxed)),
                    s.ready.retained(),
                    s.written,
                );
                // the present stage's inputs: the post time and depth (never an external slot,
                // whose producer writes it again)
                let gen_in =
                    (!s.external && stage.generating()).then(|| (posted_at, slot_depth(s)));
                (
                    i, n, tex, key_now, flip, ready, written, before, draw, g.capture, gen_in,
                )
            };
            self.cv.notify_all();
            let drawable_fits = drawable.size() == (tex.width(), tex.height())
                && key_now == key
                && drawable.pixel_format_raw() == format as usize;
            // The copy came from another queue: shown once complete (kernel wait, bounded).
            if !drawable_fits {
                // Resized or reformatted between the drawable request and the take: the image
                // goes back (unless a newer one was posted meanwhile) and the next round asks
                // for a drawable of its size, so an app that presents once is still shown.
                if let Ok(mut g) = self.state.lock() {
                    g.slots[i].drawn = before;
                    if g.frame.is_none() && !g.stop {
                        g.slots[i].usage = Use::Posted;
                        g.frame = Some((i, n));
                        shown = shown_before;
                    }
                }
                continue;
            }
            if !ready.wait(value, READY_WAIT) || failed.as_ref().is_some_and(|f| f.get()) {
                // a copy that never completed or was dropped: not drawn, the
                // slot's draw stays the earlier one
                if let Ok(mut g) = self.state.lock() {
                    g.slots[i].drawn = before;
                    g.fault = true;
                }
                continue;
            }
            // performance mode: RCAS at the render size before Core Animation's stretch, the
            // generated image's draw and the capture included (docs/designs/perfmode.md PM3)
            let sharp = crate::present::layer_sharpness(format);
            let Ok(pipeline) = pipelines.get(&self.device, format, flip, sharp) else {
                return;
            };
            // performance mode interp: a generated image first, on a drawable
            // of its own, presented on the display's clock; the real one after it
            let mut drawable = drawable;
            let mut real_at = None;
            if let Some((posted_at, depth)) = &gen_in
                && n != gen_for
            {
                let posted_at = *posted_at;
                if mid_draw != 0 {
                    self.drawn.wait(mid_draw, READY_WAIT);
                }
                let d = depth.as_ref().map(|(t, r)| (&**t, *r));
                let refresh = crate::fgstage::fallback_refresh_ns();
                if let Some(p) = stage.before(&tex, d, posted_at, refresh, &self.gen_skipped) {
                    // the generated image takes this draw's number (nothing was committed with
                    // it yet), the real image the next one
                    let real_draw = {
                        let Ok(mut g) = self.state.lock() else { return };
                        g.draws += 1;
                        let rd = g.draws;
                        g.slots[i].drawn = rd;
                        rd
                    };
                    let _pool = vmmate_metal::Pool::new();
                    let target = drawable.texture(drawable.size(), format);
                    let mut cb = queue.command_buffer();
                    let colors = [Some(vmmate_metal::ColorTarget {
                        texture: &target,
                        load: vmmate_metal::Load::DontCare,
                        layers: vmmate_metal::Layers::SINGLE,
                    })];
                    let enc = cb.render_pass(&vmmate_metal::RenderPass::colors(&colors));
                    enc.set_pipeline(pipeline);
                    enc.set_fragment_texture(0, &p.mid);
                    enc.draw(vmmate_metal::Primitive::Triangle, 0, 3, 1, 0);
                    cb.encode_signal(&self.drawn, draw);
                    match p.at {
                        Some((gen_at, _)) => cb.present_drawable_at(
                            &drawable,
                            vmmate_metal::displaylink::continuous_ns_to_host_seconds(gen_at),
                        ),
                        None => cb.present_drawable(&drawable),
                    }
                    cb.commit();
                    if self.flush.load(std::sync::atomic::Ordering::Relaxed) {
                        vmmate_metal::remote::flush_transactions();
                    }
                    if let Ok(mut g) = self.state.lock() {
                        g.committed = draw;
                    }
                    if let Some(f) = &self.feedback
                        && let Ok(mut s) = f.lock()
                    {
                        s.on_generated(posted_ns);
                    }
                    self.generated
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    crate::interp::count_generated(p.made);
                    mid_draw = draw;
                    gen_for = n;
                    draw = real_draw;
                    real_at = Some(p.at.map_or(Err(p.real_after), |(_, r)| Ok(r)));
                    let next = layer.next_drawable().filter(|d| {
                        d.size() == (tex.width(), tex.height())
                            && d.pixel_format_raw() == format as usize
                    });
                    let Some(next) = next else {
                        // no drawable for the real image now: posted again (unless a newer one
                        // was) and drawn next round; its draw stays the generated image's
                        if let Ok(mut g) = self.state.lock() {
                            g.slots[i].drawn = mid_draw;
                            if g.frame.is_none() && !g.stop {
                                g.slots[i].usage = Use::Posted;
                                g.frame = Some((i, n));
                                shown = shown_before;
                            }
                        }
                        continue;
                    };
                    drawable = next;
                }
            }
            let target = drawable.texture(drawable.size(), format);
            let _pool = vmmate_metal::Pool::new();
            let mut cb = queue.command_buffer();
            if let Some((e, v)) = self.state.lock().ok().and_then(|mut g| g.incb_done.take()) {
                cb.encode_wait(&e, v);
            }
            let colors = [Some(vmmate_metal::ColorTarget {
                texture: &target,
                load: vmmate_metal::Load::DontCare,
                layers: vmmate_metal::Layers::SINGLE,
            })];
            let enc = cb.render_pass(&vmmate_metal::RenderPass::colors(&colors));
            enc.set_pipeline(pipeline);
            enc.set_fragment_texture(0, &tex);
            enc.draw(vmmate_metal::Primitive::Triangle, 0, 3, 1, 0);
            if capture {
                self.capture_draw(&mut cb, pipeline, &tex, (n, draw), format);
            }
            cb.encode_signal(&self.drawn, draw);
            if let Some(f) = &self.feedback {
                let f = f.clone();
                let p = presented.clone();
                drawable.on_presented(Box::new(move |at| {
                    let shown_ns = Some(secs_to_ns(at)).filter(|&t| t != 0);
                    if shown_ns.is_some()
                        && let Some(p) = &p
                    {
                        p.fetch_max(n, Relaxed);
                    }
                    if let Ok(mut s) = f.lock() {
                        s.on_presented(posted_ns, shown_ns);
                    }
                }));
            }
            match real_at {
                None => cb.present_drawable(&drawable),
                Some(Ok(at)) => cb.present_drawable_at(
                    &drawable,
                    vmmate_metal::displaylink::continuous_ns_to_host_seconds(at),
                ),
                Some(Err(after)) => cb.present_drawable_after(&drawable, after.as_secs_f64()),
            }
            cb.commit();
            if self.flush.load(Relaxed) {
                vmmate_metal::remote::flush_transactions();
            }
            let posted_now = if let Ok(mut g) = self.state.lock() {
                g.committed = draw;
                g.spare_for = hdr.is_sdr().then_some((w, h, key));
                g.posted
            } else {
                0
            };
            let arm_repeat = repeat_action(RepeatCheck {
                n,
                posted: posted_now,
                presented: presented.as_ref().map_or(0, |a| a.load(Relaxed)),
                repeated,
                flush: self.flush.load(Relaxed),
                external,
                generated: gen_in.is_some(),
                enabled: presented.is_some(),
                elapsed: Duration::ZERO,
            }) != RepeatAction::Drop;
            if let Some((at, _)) = gen_in {
                self.keep_prev(&mut stage, i, tex, at);
            } else if arm_repeat {
                pending = Some(PendingRepeat {
                    slot: i,
                    n,
                    tex,
                    at: Instant::now(),
                    gpu_done: false,
                });
            }
        }
    }
}

impl Shared {
    /// Moves the present feedback gathered since the last call into the boundary stats and
    /// logs its summary line when one is due (the feed thread, once per image); `last`: the
    /// feed stops or went idle, so the summary covers whatever its window holds.
    fn report_feedback(&self, last: bool) {
        let Some(f) = &self.feedback else { return };
        let (d, line) = {
            let Ok(mut s) = f.lock() else { return };
            let now = host_now_ns();
            (
                s.take(),
                if last {
                    s.final_summary(now)
                } else {
                    s.summary(now)
                },
            )
        };
        use vmmate_bstats::{col, unix::add};
        for (c, v) in [
            (col::DISP_FRAMES, d.displayed),
            (col::DISP_DROP, d.dropped),
            (col::P2D_NS, d.p2d_ns),
            (col::DISP_LATE, d.late),
            (col::ANIM_ERR_NS, d.anim_err_ns),
        ] {
            if v != 0 {
                add(c, v);
            }
        }
        if let Some(line) = line {
            eprintln!("vmmate-gpu: {line}");
        }
    }
}

/// The depth copy a slot's last post carried and whether it is reversed (B4).
fn slot_depth(s: &Slot) -> Option<(Arc<Texture>, bool)> {
    s.depth_on.and_then(|r| s.depth.clone().map(|d| (d, r)))
}

impl Shared {
    /// `cur` (slot `i`, posted at `at`, shown) becomes the present stage's previous real
    /// image: its slot is held ([`Use::Prev`]), the one held before is given back.
    fn keep_prev(
        &self,
        stage: &mut crate::fgstage::Stage,
        i: usize,
        cur: Arc<Texture>,
        at: Instant,
    ) {
        if !stage.keeps_prev() {
            return;
        }
        let Ok(mut g) = self.state.lock() else { return };
        if let Some(old) = stage.prev_slot()
            && old != i
            && let Some(s) = g.slots.get_mut(old)
            && s.usage == Use::Prev
        {
            s.usage = Use::Free;
        }
        stage.set_prev(None);
        if stage.generating()
            && let Some(s) = g.slots.get_mut(i)
            && Arc::ptr_eq(&s.tex, &cur)
            && !s.external
        {
            s.usage = Use::Prev;
            stage.set_prev(Some((i, cur, at)));
        }
        drop(g);
        self.cv.notify_all();
    }
}

/// Feeds by `CAMetalLayer` (its address: several retains of one layer share its feed).
type Registry = HashMap<usize, (Arc<MetalLayer>, Arc<LayerFeed>)>;

fn registry() -> &'static Mutex<Registry> {
    static R: OnceLock<Mutex<Registry>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Present feedback (BET-PRESENT S1, C1): layer feeds count what the display did with each
/// image and their thread runs at user-interactive QoS, unless `VMMATE_PRESENT_FEEDBACK=0`.
/// One switch for both: a `=0` arm changes the feed thread's scheduling as well as dropping
/// the measurement, so an A/B of the measurement cost alone needs the QoS held equal.
fn present_feedback() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        vmmate_gpucmd::dispstats::switch(
            vmmate_brand::var("VMMATE_PRESENT_FEEDBACK").ok().as_deref(),
        )
    })
}

/// One-shot repeat of an unshown remote-context draw (`VMMATE_PRESENT_REPEAT`): on unless
/// exactly `"0"`. Needs present feedback (the drawables' presented handlers tell whether an
/// image reached the screen).
fn present_repeat() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| vmmate_brand::var("VMMATE_PRESENT_REPEAT").ok().as_deref() != Some("0"))
}

/// Now on the presented handlers' clock (CACurrentMediaTime, `mach_absolute_time`), in ns.
fn host_now_ns() -> u64 {
    secs_to_ns(vmmate_metal::displaylink::host_now_seconds())
}

fn secs_to_ns(s: f64) -> u64 {
    if s > 0.0 { (s * 1e9) as u64 } else { 0 }
}

/// The feed thread composes frames for the display, like the presenter thread:
/// at user-interactive QoS it stays on P-cores under load.
fn user_interactive() {
    #[cfg(target_os = "macos")]
    // SAFETY: sets the calling thread's own QoS class.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
    }
}

/// Drawables a feed layer keeps (BET-PRESENT C0, S1b): 2 unless `VMMATE_FEED_DRAWABLES` is `0`
/// or `3` (Core Animation's default of 3). With 2, an image presented faster than the display
/// queues behind one refresh less; a feed draw that misses its refresh then shows the previous
/// image one refresh longer instead of being absorbed (present feedback counts it as late).
/// In-CB presents (`incb`: `VMMATE_PRESENT_INCB` on with zero-copy presents on, since only a
/// zero-copy present goes in-CB; docs/designs/present-incb.md) always keep 3: the feed parks one
/// as a spare, and with only 2 the app would be left a single drawable, bringing back the
/// `nextDrawable` block that held every app at the compositor's pace.
pub fn feed_drawables_for(v: Option<&str>, incb: bool) -> usize {
    match v.map(str::trim) {
        _ if incb => 3,
        Some("0" | "3") => 3,
        _ => 2,
    }
}

fn feed_drawables() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        feed_drawables_for(
            vmmate_brand::var("VMMATE_FEED_DRAWABLES").ok().as_deref(),
            crate::present::incb_on() && crate::present::zero_copy_mode() > 0,
        )
    })
}

/// Starts the feed of `layer` (drawing on a queue of `device`) when it has none: done by
/// whoever registers the layer for presents (the display core, under its own map's lock, so a
/// present racing the layer's release can never start a feed nobody releases). The layer is
/// shown in step with the display (whole images) whatever API presents into it.
pub fn open_layer_feed(layer: &Arc<MetalLayer>, device: &Device) -> Result<Arc<LayerFeed>, String> {
    let mut r = registry().lock().map_err(|_| "layer feeds poisoned")?;
    let key = layer.raw() as usize;
    if let Some((_, f)) = r.get(&key) {
        return Ok(f.clone());
    }
    layer.set_display_sync(true);
    layer.set_maximum_drawable_count(feed_drawables());
    let f = Arc::new(LayerFeed::start(layer.clone(), device)?);
    r.insert(key, (layer.clone(), f.clone()));
    Ok(f)
}

/// The feed of `layer` ([`open_layer_feed`]); an error when there is none (the layer was
/// released, or never registered): the present is dropped.
pub fn layer_feed(layer: &Arc<MetalLayer>) -> Result<Arc<LayerFeed>, String> {
    let r = registry().lock().map_err(|_| "layer feeds poisoned")?;
    r.get(&(layer.raw() as usize))
        .map(|(_, f)| f.clone())
        .ok_or_else(|| "layer released (no feed)".to_string())
}

/// The window's last user let go of `layer`: its feed stops once the presents still
/// holding it are done.
pub fn release_layer_feed(layer: &Arc<MetalLayer>) {
    if let Ok(mut r) = registry().lock() {
        r.remove(&(layer.raw() as usize));
    }
}

/// Whether `layer` has a feed in the registry.
pub fn has_layer_feed(layer: &Arc<MetalLayer>) -> bool {
    registry()
        .lock()
        .is_ok_and(|r| r.contains_key(&(layer.raw() as usize)))
}

/// Posts `w` and returns its number and, for `sync_interval` > 0, the wait for the image
/// before it.
pub(crate) fn post(feed: &Arc<LayerFeed>, w: FeedWrite, sync_interval: u32) -> (u64, FeedWait) {
    let n = w.post();
    let wait = if sync_interval > 0 && n > 1 {
        FeedWait(Some((feed.clone(), n - 1)))
    } else {
        FeedWait::none()
    };
    (n, wait)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repeat_check() -> RepeatCheck {
        RepeatCheck {
            n: 6,
            posted: 6,
            presented: 3,
            repeated: 0,
            flush: true,
            external: false,
            generated: false,
            enabled: true,
            elapsed: REPEAT_AFTER,
        }
    }

    #[test]
    fn repeat_when_not_shown_at_deadline() {
        let mut c = repeat_check();
        assert_eq!(repeat_action(c), RepeatAction::Repeat);

        c.elapsed = REPEAT_AFTER + Duration::from_millis(25);
        assert_eq!(repeat_action(c), RepeatAction::Repeat);

        // handler never ran
        c.elapsed = REPEAT_AFTER;
        c.presented = 0;
        assert_eq!(repeat_action(c), RepeatAction::Repeat);
    }

    #[test]
    fn repeat_not_before_deadline() {
        let mut c = repeat_check();
        c.elapsed = Duration::ZERO;
        assert_eq!(repeat_action(c), RepeatAction::Wait(REPEAT_AFTER));

        c.elapsed = REPEAT_AFTER - Duration::from_millis(1);
        assert_eq!(
            repeat_action(c),
            RepeatAction::Wait(Duration::from_millis(1)),
        );
    }

    #[test]
    fn repeat_not_when_shown() {
        let mut c = repeat_check();
        c.presented = c.n;
        assert_eq!(repeat_action(c), RepeatAction::Drop);

        c.presented = c.n + 1;
        assert_eq!(repeat_action(c), RepeatAction::Drop);
    }

    #[test]
    fn repeat_not_when_newer_image_posted() {
        let mut c = repeat_check();
        c.posted = c.n + 1;
        assert_eq!(repeat_action(c), RepeatAction::Drop);
    }

    #[test]
    fn repeat_not_twice() {
        let mut c = repeat_check();
        c.repeated = c.n;
        assert_eq!(repeat_action(c), RepeatAction::Drop);

        // a later image is still eligible once
        c.n += 1;
        c.posted = c.n;
        assert_eq!(repeat_action(c), RepeatAction::Repeat);
    }

    #[test]
    fn repeat_not_for_external_slot() {
        let mut c = repeat_check();
        c.external = true;
        assert_eq!(repeat_action(c), RepeatAction::Drop);
    }

    #[test]
    fn repeat_not_without_flush() {
        let mut c = repeat_check();
        c.flush = false;
        assert_eq!(repeat_action(c), RepeatAction::Drop);
    }

    #[test]
    fn repeat_not_when_generated_or_disabled() {
        let mut c = repeat_check();
        c.generated = true;
        assert_eq!(repeat_action(c), RepeatAction::Drop);

        let mut c = repeat_check();
        c.enabled = false;
        assert_eq!(repeat_action(c), RepeatAction::Drop);

        let mut c = repeat_check();
        c.n = 0;
        assert_eq!(repeat_action(c), RepeatAction::Drop);
    }
}
