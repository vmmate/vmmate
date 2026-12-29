//! In-process present (PR1, `VMMATE_PRESENT_INPROC=1`, docs/designs/present-inproc.md): a window that
//! presents through the executor gets a `CAMetalLayer` as the root of a remote `CAContext`, offered to
//! the presenter in its frame header. Once the presenter hosts it (its ack, `<frames>/.hosted`), the
//! window's Presents go into the layer (the feed path) instead of the frame file, which still
//! gets one copy a second. The rules are vmmate-presentlink's [`AppLink`]; this module holds the
//! layers and contexts and applies its steps. On by default; `VMMATE_PRESENT_INPROC=0` turns it off.
//!
//! Locks: [`links`] is taken first, then the frame registry and a frame (as [`FrameSink::target`]
//! does); [`forget`] is called with neither held.

use super::{GPU_COPY_FAILURES, Locate};
use crate::Frame;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use vmmate_gpu::PresentInfo;
use vmmate_metal::remote::{ClipLayer, RemoteContext, transaction};
use vmmate_metal::{Device, MetalLayer, PixelFormat};
use vmmate_presentlink::{AckCache, Action, AppLink, Crop, Eligible, Note, Presenter, SwapChains};

/// `VMMATE_PRESENT_INPROC` (on unless `=0`; read once).
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| vmmate_switches::PRESENT_INPROC.on())
}

/// Where a Present goes.
pub(crate) enum Route {
    /// The frame file (the path before PR1).
    Frame,
    /// The in-process layer and the frame file; whether the presenter hosts the layer.
    Both(Arc<MetalLayer>, bool),
    /// The in-process layer only.
    Layer(Arc<MetalLayer>),
}

/// One top-level window's link.
struct Entry {
    link: AppLink,
    /// The swap chain windows presenting into it (one at a time gets a layer).
    chains: SwapChains,
    layer: Option<Arc<MetalLayer>>,
    /// The layer's clipping root ([`crop_on`] only).
    clip: Option<ClipLayer>,
    ctx: Option<RemoteContext>,
    /// The placement last given to the layer ([`Geom`]).
    placed: Option<Geom>,
}

impl Entry {
    fn release(&mut self) {
        self.ctx = None;
        if let Some(c) = self.clip.take() {
            transaction(|| drop(c));
        }
        if let Some(l) = self.layer.take() {
            vmmate_gpu::release_layer_feed(&l);
        }
        self.placed = None;
    }
}

/// Links by top-level window. At most [`MAX_LINKS`]: a window beyond them presents to its frame.
fn links() -> &'static Mutex<HashMap<u64, Entry>> {
    static L: OnceLock<Mutex<HashMap<u64, Entry>>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(HashMap::new()))
}

const MAX_LINKS: usize = 16;

fn ack() -> &'static Mutex<AckCache> {
    static A: OnceLock<Mutex<AckCache>> = OnceLock::new();
    A.get_or_init(|| Mutex::new(AckCache::default()))
}

/// `VMMATE_PRESENT_INPROC_SCALED` (on unless `=0`; on since its Heaven ABBA, FPS B/A 1.204): a scaled Present (a DPI-unaware window on a
/// Retina screen, an emulated display mode) goes to the in-process layer too; its drawable
/// keeps the swap chain's size and Core Animation scales it to the layer's bounds when it
/// composites, so the executor's scaling pass into the frame is skipped while hosted.
fn scaled_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        vmmate_presentlink::switch_on(
            std::env::var("VMMATE_PRESENT_INPROC_SCALED")
                .ok()
                .as_deref(),
        )
    })
}

/// `VMMATE_PRESENT_INPROC_CROP` (read once, on unless `=0`): an image not wholly on its frame's
/// surface (FFXIV) goes to the in-process layer too, inside a clipping root ([`ClipLayer`]) over
/// the part on the surface, so the layer keeps the whole image's size and the root crops it.
fn crop_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        vmmate_presentlink::switch_on(std::env::var("VMMATE_PRESENT_INPROC_CROP").ok().as_deref())
    })
}

/// `VMMATE_PRESENT_WHY` (read once): the route log, on with boundary stats unless `=0`.
fn why_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        vmmate_presentlink::why_on(
            std::env::var("VMMATE_PRESENT_WHY").ok().as_deref(),
            vmmate_bstats::enabled(),
        )
    })
}

/// Logs window `root`'s route reason when it changed (`why_on` only).
fn log_why(root: u64, why: Option<&'static str>) {
    static LOG: OnceLock<Mutex<vmmate_presentlink::WhyLog>> = OnceLock::new();
    if !why_on() {
        return;
    }
    let note = LOG
        .get_or_init(Default::default)
        .lock()
        .map_or(Note::Quiet, |mut l| l.note(root, why));
    match (note, why) {
        (Note::Quiet, _) => {}
        (Note::Capped, _) => eprintln!(
            "winemagic: present route: log capped at {} lines, quiet from here",
            vmmate_presentlink::WHY_LINES
        ),
        (Note::Line, Some(w)) => eprintln!("winemagic: present route: window {root:#x} frame: {w}"),
        (Note::Line, None) => eprintln!("winemagic: present route: window {root:#x} hosted layer"),
    }
}

/// A layer's placement: the image's rect on the frame's surface (the part on it, with
/// [`crop_on`]), the surface's height, whether Core Animation scales it with the nearest filter (a
/// scaled Present whose present filter resolves to nearest, e.g. `auto` at an exact 2x, as the
/// frame route draws it), and the whole image relative to that rect ([`Crop::image`]).
type Geom = ([u32; 4], u32, bool, [i64; 4]);

/// Places `layer` at `g`, inside `clip` when it has one (one transaction).
fn place(layer: &MetalLayer, clip: Option<&ClipLayer>, (rect, surface_h, nearest, image): Geom) {
    transaction(|| {
        let at = vmmate_presentlink::layer_position(rect, surface_h);
        match clip {
            Some(c) => {
                c.set_placement(at);
                layer.set_placement(vmmate_presentlink::crop_position(image, rect[3]));
            }
            None => layer.set_placement(at),
        }
        layer.set_nearest_filter(nearest);
    });
}

/// The part of an image on its frame's surface ([`vmmate_presentlink::crop_frame`]) a layer
/// shows: all of it, or with `crop` any part (the layer's bounds would squash a cropped image
/// without a clipping root).
fn surface_part(c: Option<Crop>, size: (u32, u32), crop: bool) -> Result<Crop, &'static str> {
    match c {
        None => Err("off the frame's surface"),
        Some(c) if !crop && (c.clip[2], c.clip[3]) != size => {
            Err("not wholly on the frame's surface (VMMATE_PRESENT_INPROC_CROP=0)")
        }
        Some(c) => Ok(c),
    }
}

/// The presenter shows nothing of the frame under a hosted layer, so a layer must cover the whole
/// `visible` rect (screen coordinates; its top-left is the surface's): a program with menus,
/// toolbars or bars around its picture (Paint.NET) stays on the frame. `surface` can be larger
/// (win32u rounds it up to 128 pixels). A strip of up to 2 pixels (rounding of a scaled image) is
/// let through.
fn covers(clip: [u32; 4], visible: [i32; 4], surface: (u32, u32)) -> bool {
    let [x, y, w, h] = clip;
    let shown = |a: i32, b: i32, all: u32| {
        u32::try_from(i64::from(b) - i64::from(a)).map_or(0, |n| n.min(all))
    };
    let end = |at: u32, len: u32, all: u32| all.saturating_sub(at.saturating_add(len));
    w > 0
        && h > 0
        && x <= 2
        && y <= 2
        && end(x, w, shown(visible[0], visible[2], surface.0)) <= 2
        && end(y, h, shown(visible[1], visible[3], surface.1)) <= 2
}

/// An image's origin on the screen and its size, in pixels.
type Place = ((i32, i32), (u32, u32));

/// Where the layer shows a Present on the screen (origin, size in pixels): as presented, or for a
/// scaled one (`fit`, [`crate::fit_present`]) the image it is scaled to, when `scaled` allows it
/// and no bars surround it (the presenter hides its own surface under a host, so bars would not
/// be drawn).
fn layer_image(
    fit: Option<crate::Fit>,
    origin: (i32, i32),
    size: (u32, u32),
    scaled: bool,
) -> Result<Place, &'static str> {
    match fit {
        None => Ok((origin, size)),
        Some(_) if !scaled => Err("scaled (VMMATE_PRESENT_INPROC_SCALED=0)"),
        Some(f) if f.canvas != f.image => Err("scaled with bars"),
        Some(f) => {
            let [l, t, r, b] = f.image.map(i64::from);
            match (u32::try_from(r - l), u32::try_from(b - t)) {
                (Ok(iw), Ok(ih)) if iw > 0 && ih > 0 => Ok(((f.image[0], f.image[1]), (iw, ih))),
                _ => Err("scaled to an empty image"),
            }
        }
    }
}

impl Frame {
    /// The swap chain image's rectangle on this frame's surface for an in-process layer, or the
    /// rule that keeps the Present off one: a frame the GPU cannot use as-is (unpadded, or staged),
    /// a scaled Present with bars or with `VMMATE_PRESENT_INPROC_SCALED=0` (display
    /// modes), a window other windows clip (Chromium), an image that leaves part of the window
    /// uncovered ([`covers`]), or one not wholly on the surface (unless [`crop_on`]). Also the whole image relative to the rectangle ([`Crop::image`]).
    fn inproc_rect(
        &self,
        hwnd: u64,
        sx: i32,
        sy: i32,
        w: u32,
        h: u32,
        scaling: u32,
    ) -> Result<([u32; 4], bool, [i64; 4]), &'static str> {
        if !self.len.is_multiple_of(crate::FILE_ALIGN) {
            return Err("frame file not padded (staged copies)");
        }
        if self.gpu_present.sync.failures.load(Ordering::Acquire) >= GPU_COPY_FAILURES {
            return Err("GPU copies into the frame failed");
        }
        if crate::clip_region(hwnd).is_some() {
            return Err("clipped by other windows");
        }
        let rect = |o: usize| [0, 1, 2, 3].map(|i| self.read_u32(o + i * 4) as i32);
        let fit = crate::fit_present(
            scaling,
            self.virtual_client(),
            self.client(),
            rect(48),
            rect(80),
            (sx, sy),
            (w, h),
        );
        let (origin, size) = layer_image(fit, (sx, sy), (w, h), scaled_on())?;
        let nearest = fit.is_some()
            && vmmate_upscale::profile::PresentFilter::current().resolve((w, h), size)
                == vmmate_upscale::profile::PresentFilter::Nearest;
        let (vx, vy) = (self.read_u32(80) as i32, self.read_u32(84) as i32);
        let c = vmmate_presentlink::crop_frame(origin, (vx, vy), size, (self.width, self.height));
        let c = surface_part(c, size, crop_on())?;
        if !covers(c.clip, rect(80), (self.width, self.height)) {
            return Err("covers only part of the window");
        }
        Ok((c.clip, nearest, c.image))
    }
}

/// A new in-process layer and its remote context (None: this macOS or render server has none), its
/// feed started with transaction flushes and in-order copies (T79-PR1: on the layer copy queue
/// every next frame's command buffer waits for the copy, so a GPU-bound game lost ~2 %). With
/// [`crop_on`] the context's root is a clipping layer holding it.
fn make_layer(g: Geom) -> Option<(Arc<MetalLayer>, Option<ClipLayer>, RemoteContext)> {
    let device = Device::system_default()?;
    let layer = MetalLayer::new_offscreen()?;
    layer.set_device(&device);
    layer.set_pixel_format(PixelFormat::Bgra8Unorm);
    let clip = if crop_on() {
        Some(ClipLayer::new(&layer)?)
    } else {
        None
    };
    place(&layer, clip.as_ref(), g);
    let ctx = match &clip {
        Some(c) => RemoteContext::with_clip(c)?,
        None => RemoteContext::new(&layer)?,
    };
    let layer = Arc::new(layer);
    let feed = vmmate_gpu::open_layer_feed(&layer, &device).ok()?;
    feed.set_flush(true);
    feed.set_copy_in_order(true);
    Some((layer, clip, ctx))
}

/// Decides where the Present `p` of a window whose top-level window is `root` (client origin at
/// screen (`sx`, `sy`)) goes. Called by [`FrameSink::target`] for zero-copy Presents with the switch
/// on, on the executor's drain thread.
pub(crate) fn route(
    p: &PresentInfo,
    root: u64,
    sx: i32,
    sy: i32,
    locate: &Locate<'_>,
    other_layer: bool,
) -> Route {
    let now = vmmate_presentlink::now_ns();
    let presenter = {
        let Ok(mut a) = ack().lock() else {
            return Route::Frame;
        };
        // an ack whose presenter exited is no presenter (not 2 s of a stale heartbeat)
        let read = || {
            crate::frames_dir()
                .and_then(|d| vmmate_presentlink::file::read_ack(&d))
                .filter(|a| vmmate_presentlink::file::pid_alive(a.presenter_pid))
        };
        Presenter::from_ack(a.get(now, read), root, now)
    };
    // Before the first offer there is no ack (the presenter writes one once it hosts something):
    // a live doorbell reader is the presenter's sign of life then.
    let presenter = Presenter {
        fresh: presenter.fresh || crate::doorbell::has_reader(),
        ..presenter
    };
    let Ok(mut links) = links().lock() else {
        return Route::Frame;
    };
    if !links.contains_key(&root) && links.len() >= MAX_LINKS {
        log_why(root, Some("every link is taken (MAX_LINKS)"));
        return Route::Frame;
    }
    let mut geometry = Err("no frame of this process for its top-level window");
    let mut hidden = false;
    crate::with_own_frame(root, |fr| {
        hidden = fr.read_u32(100) == crate::HIDDEN;
        geometry = fr
            .inproc_rect(p.hwnd, sx, sy, p.width, p.height, p.scaling)
            .map(|(r, nearest, image)| (r, fr.height, nearest, image));
    });
    // A hidden window is not shown by the presenter (it drops its host): its link waits, so a
    // minimised game is hosted again at once when restored instead of timing out its offer.
    if hidden {
        log_why(root, Some("hidden"));
        return Route::Frame;
    }
    let e = links.entry(root).or_insert_with(|| Entry {
        link: AppLink::default(),
        chains: SwapChains::default(),
        layer: None,
        clip: None,
        ctx: None,
        placed: None,
    });
    let eligible = Eligible {
        switch: true,
        zero_copy: p.zero_copy,
        plain: geometry.is_ok(),
        in_process: !matches!(locate, Locate::Remote(_)),
        other_layer,
        sole: e.chains.sole(now, p.hwnd),
    };
    let mut made = None;
    let step = e.link.step(now, eligible, presenter, || {
        let g = geometry.ok()?;
        let (layer, clip, ctx) = make_layer(g)?;
        let id = ctx.id();
        made = Some((layer, clip, ctx, g));
        Some(id)
    });
    if let Some((layer, clip, ctx, placed)) = made {
        e.layer = Some(layer);
        e.clip = clip;
        e.ctx = Some(ctx);
        e.placed = Some(placed);
    }
    let mut action = step.action;
    if step.withdraw {
        crate::with_own_frame(root, |fr| {
            fr.set_layer_offer(None);
        });
        drain_later(root);
    }
    if step.release {
        e.release();
    }
    if let Some(id) = e.link.offered() {
        // Every Present re-asserts the offer: a resize replaced the frame file, whose header has
        // none until written again, and the new file needs pixels.
        let mut rewritten = false;
        crate::with_own_frame(root, |fr| rewritten = fr.set_layer_offer(Some(id)));
        if rewritten && action == Action::Layer {
            action = Action::Both;
        }
        if let (Some(l), Ok(g)) = (e.layer.as_ref(), geometry)
            && e.placed != Some(g)
        {
            place(l, e.clip.as_ref(), g);
            e.placed = Some(g);
        }
    }
    if let Some(ev) = step.event {
        vmmate_bstats::unix::add(vmmate_bstats::col::PRESENT_LINK, 1);
        eprintln!(
            "winemagic: in-process present: {ev:?} window {root:#x} context {:?}",
            e.link.offered()
        );
    }
    let why = e.link.why(&eligible, &presenter);
    log_why(
        root,
        why.map(|w| match geometry {
            Err(g) if w == vmmate_presentlink::GEOMETRY => g,
            _ => w,
        }),
    );
    let hosted = matches!(e.link.state, vmmate_presentlink::State::Hosted { .. });
    let route = match (action, e.layer.clone()) {
        (Action::Frame, _) | (_, None) => Route::Frame,
        (Action::Both, Some(l)) => Route::Both(l, hosted),
        (Action::Layer, Some(l)) => Route::Layer(l),
    };
    if hosted && !matches!(route, Route::Frame) {
        vmmate_bstats::unix::add(vmmate_bstats::col::PRESENT_LAYER, 1);
    }
    if matches!(e.link.state, vmmate_presentlink::State::Idle)
        && !e.link.holds_layer()
        && !e.chains.shared(now)
    {
        links.remove(&root);
    }
    route
}

/// Releases window `root`'s withdrawn layer and context once its drain ends, without waiting for a
/// Present (a paused game). Takes [`links`] only. If the thread cannot start, the next Present does it.
fn drain_later(root: u64) {
    let _ = std::thread::Builder::new()
        .name("inproc-drain".into())
        .spawn(move || {
            std::thread::sleep(vmmate_presentlink::DRAIN + std::time::Duration::from_millis(5));
            if let Ok(mut links) = links().lock()
                && let Some(e) = links.get_mut(&root)
                && e.link.expire(vmmate_presentlink::now_ns())
            {
                e.release();
            }
        });
}

/// Window `root`'s frame is gone: its layer and context go with it. Called with no frame or registry
/// lock held.
pub(crate) fn forget(root: u64) {
    let e = links().lock().ok().and_then(|mut l| l.remove(&root));
    if let Some(mut e) = e {
        e.release();
    }
}

#[cfg(test)]
mod tests {
    use super::{covers, layer_image, surface_part};
    use crate::{Fit, SCALE_STRETCH, fit_present};
    use vmmate_presentlink::crop_frame;

    /// An image reaching past its surface (FFXIV) takes a layer only with the crop switch on, and
    /// then the layer keeps the whole image's size inside the clip over the part on the surface.
    #[test]
    fn an_image_past_the_surface_takes_a_cropped_layer_only_with_the_crop_switch() {
        let size = (1920, 1080);
        let past = crop_frame((0, -30), (0, 0), size, (1920, 1050));
        assert_eq!(
            surface_part(past, size, false),
            Err("not wholly on the frame's surface (VMMATE_PRESENT_INPROC_CROP=0)")
        );
        let c = surface_part(past, size, true).unwrap();
        assert_eq!(c.clip, [0, 0, 1920, 1050]);
        assert_eq!(c.image, [0, -30, 1920, 1080]);
        let whole = crop_frame((0, 0), (0, 0), (640, 480), (1920, 1050));
        assert_eq!(
            surface_part(whole, (640, 480), false),
            surface_part(whole, (640, 480), true)
        );
        assert_eq!(
            surface_part(whole, (640, 480), false).unwrap().image,
            [0, 0, 640, 480]
        );
        let off = crop_frame((2000, 0), (0, 0), size, (1920, 1050));
        assert_eq!(
            surface_part(off, size, true),
            Err("off the frame's surface")
        );
    }

    /// A DPI-unaware window on a 2x screen (Heaven): its 1716x1080 swap chain is shown at twice
    /// its size, so the layer covers the doubled rectangle and keeps the swap chain's drawable.
    #[test]
    fn a_dpi_scaled_present_goes_to_a_layer_over_the_scaled_image() {
        let virt = [100, 50, 1816, 1130];
        let client = [200, 100, 3632, 2260];
        let fit = fit_present(
            SCALE_STRETCH,
            Some(virt),
            client,
            client,
            client,
            (100, 50),
            (1716, 1080),
        );
        assert!(fit.is_some(), "the frame route scales it");
        assert_eq!(
            layer_image(fit, (100, 50), (1716, 1080), true),
            Ok(((200, 100), (3432, 2160)))
        );
        assert_eq!(
            layer_image(fit, (100, 50), (1716, 1080), false),
            Err("scaled (VMMATE_PRESENT_INPROC_SCALED=0)")
        );
    }

    #[test]
    fn unscaled_presents_keep_their_place_and_bars_stay_on_the_frame() {
        assert_eq!(
            layer_image(None, (5, 6), (640, 480), true),
            Ok(((5, 6), (640, 480)))
        );
        let bars = Fit {
            canvas: [0, 0, 1920, 1080],
            image: [240, 0, 1680, 1080],
        };
        assert_eq!(
            layer_image(Some(bars), (0, 0), (640, 480), true),
            Err("scaled with bars")
        );
        let empty = Fit {
            canvas: [10, 10, 10, 20],
            image: [10, 10, 10, 20],
        };
        assert_eq!(
            layer_image(Some(empty), (0, 0), (1, 1), true),
            Err("scaled to an empty image")
        );
    }

    /// Paint.NET's canvas below its toolbars: hosted, everything around it went black.
    #[test]
    fn only_an_image_over_the_whole_window_takes_a_layer() {
        // games: the surface is rounded up to 128 pixels
        for (w, h, surface) in [(1280, 720, (1280, 768)), (1920, 1080, (1920, 1152))] {
            let visible = [40, 60, 40 + w, 60 + h];
            let (w, h) = (w as u32, h as u32);
            assert!(covers([0, 0, w, h], visible, surface));
            assert!(covers([1, 2, w - 3, h - 4], visible, surface), "rounding");
            assert!(!covers([0, 40, w, h - 40], visible, surface), "a menu bar");
        }
        // Paint.NET
        let (visible, surface) = ([8, 128, 1992, 1660], (2048, 1536));
        assert!(!covers([0, 284, 1984, 1188], visible, surface), "toolbars");
        assert!(
            !covers([0, 0, 1984, 1492], visible, surface),
            "a status bar"
        );
        assert!(
            !covers([34, 0, 1950, 1532], visible, surface),
            "a left panel"
        );
        assert!(
            !covers([0, 0, 1950, 1532], visible, surface),
            "a right panel"
        );
        // a visible rect past its surface: what the surface holds
        let past = [0, 0, 4000, 4000];
        assert!(covers([0, 0, 2048, 1536], past, surface));
        assert!(!covers([u32::MAX, 0, u32::MAX, 1532], visible, surface));
        assert!(!covers([0, 0, 0, 0], [0, 0, 0, 0], surface));
        assert!(!covers([0, 0, 0, 0], visible, surface));
    }
}
