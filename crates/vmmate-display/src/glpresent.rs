//! Zero-copy OpenGL presents. SwapBuffers used to read the finished buffer back with
//! `glReadPixels` and copy it into the window's frame: under Rosetta that was most of a
//! GL game's CPU time (Apple's driver de-tiles the image and converts its pixels on the
//! CPU, then waits for the GPU). Now:
//!
//! 1. OpenGL blits the finished buffer, flipped to top-down rows, into an IOSurface
//!    (`CGLTexImageIOSurface2D` + a framebuffer object), and flushes;
//! 2. Metal copies that IOSurface straight into the frame file's pages, gated by the
//!    frame's seqlock on vmmate-gpu's presenter thread ([`SurfacePresenter`], the path
//!    Direct3D presents take).
//!
//! The CPU never touches a pixel and the app thread never waits for the GPU. Each
//! drawable rotates through [`SURFACES`] IOSurfaces, and a surface is drawn into again
//! only once Metal has finished copying it. OpenGL's writes and Metal's reads of an
//! IOSurface are ordered by the GPU driver once OpenGL has flushed (tested with a slow
//! OpenGL draw in front of every copy). Any failure falls back to the readback, per frame.
//!
//! Zero-blit presents (`VMMATE_GL_ZEROBLIT=1`, GP2, docs/designs/gl-zeroblit.md): a
//! double-buffered drawable on a desktop window's layer skips both copies. Its colour buffers
//! become a chain of 3 IOSurfaces (gl.rs `Framebuffer::chain`); SwapBuffers flushes and posts
//! the back surface itself to the layer's feed, drawn upside down ([`ZeroBlit`],
//! `vmmate_gpu::post_external`), and the next surface becomes the back buffer.

use std::ffi::c_void;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use vmmate_gpu::{Completions, FeedWait, SurfacePresenter, Target};
use vmmate_metal::{Device, IoSurface, Texture, TextureUsage};

type GLuint = u32;
type GLenum = u32;
type GLint = i32;

#[link(name = "OpenGL", kind = "framework")]
unsafe extern "C" {
    fn CGLGetCurrentContext() -> *mut c_void;
    fn CGLTexImageIOSurface2D(
        ctx: *mut c_void,
        target: GLenum,
        internal: GLenum,
        w: i32,
        h: i32,
        format: GLenum,
        ty: GLenum,
        surface: *mut c_void,
        plane: u32,
    ) -> i32;
    fn glGenTextures(n: i32, ids: *mut GLuint);
    fn glDeleteTextures(n: i32, ids: *const GLuint);
    fn glBindTexture(target: GLenum, tex: GLuint);
    fn glGenFramebuffers(n: i32, ids: *mut GLuint);
    fn glDeleteFramebuffers(n: i32, ids: *const GLuint);
    fn glBindFramebuffer(target: GLenum, fb: GLuint);
    fn glFramebufferTexture2D(
        target: GLenum,
        attach: GLenum,
        textarget: GLenum,
        tex: GLuint,
        level: GLint,
    );
    fn glCheckFramebufferStatus(target: GLenum) -> GLenum;
    fn glGetIntegerv(pname: GLenum, out: *mut GLint);
    fn glReadBuffer(mode: GLenum);
    fn glIsEnabled(cap: GLenum) -> u8;
    fn glEnable(cap: GLenum);
    fn glDisable(cap: GLenum);
    #[allow(clippy::too_many_arguments, reason = "GL's own signature")]
    fn glBlitFramebuffer(
        sx0: i32,
        sy0: i32,
        sx1: i32,
        sy1: i32,
        dx0: i32,
        dy0: i32,
        dx1: i32,
        dy1: i32,
        mask: u32,
        filter: GLenum,
    );
    fn glFlush();
}

const GL_TEXTURE_RECTANGLE: GLenum = 0x84F5;
const GL_TEXTURE_BINDING_RECTANGLE: GLenum = 0x84F6;
const GL_READ_FRAMEBUFFER: GLenum = 0x8CA8;
const GL_DRAW_FRAMEBUFFER: GLenum = 0x8CA9;
const GL_READ_FRAMEBUFFER_BINDING: GLenum = 0x8CAA;
const GL_DRAW_FRAMEBUFFER_BINDING: GLenum = 0x8CA6;
const GL_READ_BUFFER: GLenum = 0x0C02;
const GL_COLOR_ATTACHMENT0: GLenum = 0x8CE0;
const GL_FRAMEBUFFER_COMPLETE: GLenum = 0x8CD5;
const GL_RGBA: GLenum = 0x1908;
const GL_BGRA: GLenum = 0x80E1;
const GL_UNSIGNED_INT_8_8_8_8_REV: GLenum = 0x8367;
const GL_SCISSOR_TEST: GLenum = 0x0C11;
const GL_RASTERIZER_DISCARD: GLenum = 0x8C89;
const GL_COLOR_BUFFER_BIT: u32 = 0x4000;
const GL_NEAREST: GLenum = 0x2600;

/// IOSurfaces per drawable: GL blits frame n into one while Metal may still be copying
/// frame n - 1 out of the other. The GPU copy takes well under a refresh, so a paced app
/// never waits for a surface, and an unpaced one runs at most one frame ahead of the
/// copies (each surface costs width x height x 4 bytes).
pub(crate) const SURFACES: usize = 2;

/// Whether presents into a desktop window's layer are zero-blit (`VMMATE_GL_ZEROBLIT`, on by
/// default since FL1, 2026-11-10, `0` off; read once per process; tests may force it).
pub(crate) fn zero_blit_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    #[cfg(test)]
    if let Some(on) = tests::force_zero_blit() {
        return on;
    }
    *ON.get_or_init(|| zero_blit_switch(std::env::var("VMMATE_GL_ZEROBLIT").ok().as_deref()))
}

fn zero_blit_switch(v: Option<&str>) -> bool {
    v != Some("0")
}

/// A zero-blit drawable's Metal side: a texture over each of its chain's IOSurfaces (made
/// once per surface generation) and the layer feed they were posted to (weakly: a released
/// window layer's feed stops even while the drawable lives on). Its textures are retired
/// from that feed when the surfaces go (resize, drawable freed, another layer).
#[derive(Default)]
pub(crate) struct ZeroBlit {
    generation: u64,
    textures: Vec<Arc<Texture>>,
    feed: Option<std::sync::Weak<vmmate_gpu::LayerFeed>>,
}

/// What a zero-blit present waits for first, without the drawable's lock: the last use by
/// the feed of the surface that becomes the back buffer.
pub(crate) struct IdleWait(Option<(Arc<vmmate_gpu::LayerFeed>, Arc<Texture>)>);

impl IdleWait {
    pub(crate) fn none() -> IdleWait {
        IdleWait(None)
    }

    /// Waits (at most 1 s) until the feed no longer reads the surface; returns the time
    /// waited and whether it is free (false: still in use, a stalled GPU or a window that
    /// gets no drawables: that present copies instead, so nothing draws into it).
    pub(crate) fn wait(self) -> (Duration, bool) {
        let Some((feed, tex)) = self.0 else {
            return (Duration::ZERO, true);
        };
        let t0 = std::time::Instant::now();
        let idle = feed.wait_external_idle(&tex, Duration::from_secs(1));
        if !idle {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                eprintln!("winemagic: GL zero-blit surface still in use after 1 s: copying")
            });
        }
        (t0.elapsed(), idle)
    }
}

impl ZeroBlit {
    /// Posts surface `back` of the chain (IOSurfaces `ids`, of surface generation
    /// `generation`; its GL writes flushed) to `layer`'s feed, drawn upside down. Returns
    /// the vsync wait for `sync_interval` > 0. Err: no feed, no Metal texture over a surface,
    /// or the feed's external slots all taken; nothing was posted then.
    pub(crate) fn post(
        &mut self,
        layer: &Arc<vmmate_metal::MetalLayer>,
        (generation, ids): (u64, &[u32]),
        back: usize,
        sync_interval: u32,
    ) -> Result<FeedWait, String> {
        let feed = vmmate_gpu::layer_feed(layer)?;
        if self.generation != generation
            || self.textures.len() != ids.len()
            || self
                .feed
                .as_ref()
                .is_some_and(|f| !std::ptr::eq(f.as_ptr(), Arc::as_ptr(&feed)))
        {
            self.reset();
        }
        if self.textures.is_empty() {
            let device = presenter()
                .and_then(|p| p.lock().ok().map(|p| p.device().clone()))
                .ok_or("no Metal device")?;
            for &id in ids {
                let io = IoSurface::lookup(id).ok_or("IOSurface lookup")?;
                let tex = device.new_texture_iosurface(&io, TextureUsage::SHADER_READ)?;
                self.textures.push(Arc::new(tex));
            }
            self.generation = generation;
        }
        let tex = self.textures.get(back).ok_or("no such surface")?;
        let (_, wait) = vmmate_gpu::post_external(&feed, tex, true, sync_interval)?;
        self.feed = Some(Arc::downgrade(&feed));
        Ok(wait)
    }

    /// The wait for surface `i`'s last use by the feed (nothing when it was never posted).
    pub(crate) fn idle(&self, i: usize) -> IdleWait {
        IdleWait(
            self.feed
                .as_ref()
                .and_then(std::sync::Weak::upgrade)
                .zip(self.textures.get(i).cloned()),
        )
    }

    /// Forgets the textures, retiring them from the feed they went to.
    pub(crate) fn reset(&mut self) {
        if let Some(feed) = self.feed.take().and_then(|f| f.upgrade()) {
            for t in &self.textures {
                feed.retire_external(t);
            }
        }
        self.textures.clear();
    }
}

impl Drop for ZeroBlit {
    fn drop(&mut self) {
        self.reset();
    }
}

/// The process's Metal side of GL presents (device, queue, presenter thread), made on
/// first use; None without a Metal device.
fn presenter() -> Option<&'static Mutex<SurfacePresenter>> {
    static P: OnceLock<Option<Mutex<SurfacePresenter>>> = OnceLock::new();
    P.get_or_init(|| {
        Device::system_default()
            .and_then(|d| SurfacePresenter::new(d).ok())
            .map(Mutex::new)
    })
    .as_ref()
}

/// The copy fallback of a desktop window's layer (no IOSurface zero copy in this context):
/// `w` x `h` read-back pixels (BGRA, bottom-up as GL stores them) into `layer` through its
/// feed. None: not presented (no Metal, a failure); Some: the vsync wait, for the caller to
/// do after releasing its locks.
pub(crate) fn present_layer_pixels(
    layer: &Arc<vmmate_metal::MetalLayer>,
    (w, h): (u32, u32),
    bottom_up: &[u8],
    sync_interval: u32,
) -> Option<FeedWait> {
    let pitch = w as usize * 4;
    if w == 0 || h == 0 || bottom_up.len() < pitch * h as usize {
        return None;
    }
    // the feed's slot is taken without the presenter's lock (other windows present meanwhile)
    let r = SurfacePresenter::present_layer_bytes_shared(
        presenter()?,
        bottom_up,
        (w, h),
        true,
        layer,
        sync_interval,
    );
    match r {
        Ok(wait) => Some(wait),
        Err(e) => {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| eprintln!("winemagic: GL layer copy present failed: {e}"));
            None
        }
    }
}

/// Single-buffered drawables on a desktop window's layer present at every glFlush; those
/// presents are coalesced to one per refresh ([`FLUSH_INTERVAL`]) without losing the last
/// one: a flush inside the interval is recorded per layer and presented by a timer thread
/// when the interval ends (unless a later present came first), straight from the drawable's
/// colour IOSurface (no GL call: the app's thread may never call GL again).
pub(crate) const FLUSH_INTERVAL: Duration = Duration::from_nanos(16_666_667);

struct PendingFlush {
    layer: Arc<vmmate_metal::MetalLayer>,
    surface: IoSurface,
    due: std::time::Instant,
}

#[derive(Default)]
struct Flushes {
    /// Per layer (its CAMetalLayer address): when it last presented.
    last: std::collections::HashMap<usize, std::time::Instant>,
    pending: std::collections::HashMap<usize, PendingFlush>,
    thread: bool,
}

fn flushes() -> &'static (Mutex<Flushes>, std::sync::Condvar) {
    static F: OnceLock<(Mutex<Flushes>, std::sync::Condvar)> = OnceLock::new();
    F.get_or_init(Default::default)
}

/// Whether a single-buffered present into `layer` goes out now (the interval since its last
/// one ended; recorded as presented and any pending one dropped) or is deferred
/// ([`defer_flush`]).
pub(crate) fn flush_due(layer: &Arc<vmmate_metal::MetalLayer>) -> bool {
    let key = layer.raw() as usize;
    let now = std::time::Instant::now();
    let Ok(mut f) = flushes().0.lock() else {
        return true;
    };
    if f.last.get(&key).is_some_and(|t| now < *t + FLUSH_INTERVAL) {
        return false;
    }
    f.last.insert(key, now);
    f.pending.remove(&key);
    true
}

/// Records a coalesced flush of `layer`: the drawable's colour buffer (IOSurface `surface`,
/// bottom-up, flushed) is presented when the layer's interval ends.
pub(crate) fn defer_flush(layer: &Arc<vmmate_metal::MetalLayer>, surface: u32) {
    let Some(io) = IoSurface::lookup(surface) else {
        return;
    };
    let key = layer.raw() as usize;
    let (lock, cv) = flushes();
    let Ok(mut f) = lock.lock() else {
        return;
    };
    let due = f
        .last
        .get(&key)
        .map_or_else(std::time::Instant::now, |t| *t + FLUSH_INTERVAL);
    f.pending.insert(
        key,
        PendingFlush {
            layer: layer.clone(),
            surface: io,
            due,
        },
    );
    if !f.thread {
        f.thread = std::thread::Builder::new()
            .name("vmm-gl-flush".into())
            .spawn(flush_thread)
            .is_ok();
    }
    cv.notify_all();
}

/// Presents deferred flushes when they are due.
fn flush_thread() {
    let (lock, cv) = flushes();
    let Ok(mut f) = lock.lock() else { return };
    loop {
        let now = std::time::Instant::now();
        let due: Vec<usize> = f
            .pending
            .iter()
            .filter(|(_, p)| p.due <= now)
            .map(|(k, _)| *k)
            .collect();
        for key in due {
            let Some(p) = f.pending.remove(&key) else {
                continue;
            };
            f.last.insert(key, now);
            drop(f);
            present_surface(&p);
            f = match lock.lock() {
                Ok(f) => f,
                Err(_) => return,
            };
        }
        let next = f.pending.values().map(|p| p.due).min();
        f = match next {
            Some(t) => match cv.wait_timeout(f, t.saturating_duration_since(now)) {
                Ok((f, _)) => f,
                Err(_) => return,
            },
            None => match cv.wait(f) {
                Ok(f) => f,
                Err(_) => return,
            },
        };
    }
}

fn present_surface(p: &PendingFlush) {
    let _pool = vmmate_metal::Pool::new();
    let Some(sp) = presenter() else {
        return;
    };
    let Ok(device) = sp.lock().map(|g| g.device().clone()) else {
        return;
    };
    let Ok(tex) = device.new_texture_iosurface(&p.surface, TextureUsage::SHADER_READ) else {
        return;
    };
    // the feed's slot is taken without the presenter's lock (other windows present meanwhile)
    if let Err(e) = SurfacePresenter::present_layer_flipped_shared(sp, &tex, &p.layer) {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| eprintln!("winemagic: GL deferred flush present failed: {e}"));
    }
}

/// One IOSurface as both a GL colour attachment and a Metal texture.
struct Surface {
    // Drop order: the texture before the surface under it (Metal retains it anyway).
    mtl: Texture,
    _io: IoSurface,
    tex: GLuint,
    fbo: GLuint,
    /// The last present that copies from it (see `SurfacePresenter::completed`).
    last: u64,
}

/// A drawable's present surfaces (in its framebuffer's context).
#[derive(Default)]
pub(crate) struct ZeroCopy {
    surfaces: Vec<Surface>,
    next: usize,
    /// Surface creation failed in this context: read back from now on.
    unsupported: bool,
}

/// Where a GL present goes.
pub(crate) enum Dest<'a> {
    /// The frame of top-level window `root`, the drawable's client origin at screen
    /// position `origin`, with the HUD box `hud` drawn over it (frame-metrics.md).
    Frame {
        root: u64,
        origin: (i32, i32),
        hud: Option<String>,
    },
    /// A winemac desktop window's Metal layer, with the drawable's swap interval
    /// (display "desktop" on winemagic's GL).
    Layer(&'a Arc<vmmate_metal::MetalLayer>, u32),
}

impl ZeroCopy {
    /// Presents `w` x `h` pixels of colour attachment `attachment` of `src_fbo` (bottom-up,
    /// as GL stores them) to `dest`. None: not done (no frame mapping fit for the GPU, no
    /// Metal, a failure); the caller reads back instead. Some: done, with the vsync wait
    /// for a layer's feed, which the caller does after releasing its locks.
    ///
    /// # Safety
    /// The framebuffer's context is current on this thread; `src_fbo` is complete and at
    /// least `w` x `h`.
    pub(crate) unsafe fn present(
        &mut self,
        src_fbo: GLuint,
        attachment: u32,
        (w, h): (i32, i32),
        dest: Dest<'_>,
    ) -> Option<FeedWait> {
        if self.unsupported || w <= 0 || h <= 0 {
            return None;
        }
        let p = presenter()?;
        let i = self.next % SURFACES;
        if i >= self.surfaces.len() {
            let made = p
                .lock()
                .ok()
                .and_then(|p| Surface::new(p.device(), w as u32, h as u32));
            match made {
                Some(s) => self.surfaces.push(s),
                None => {
                    self.unsupported = true;
                    return None;
                }
            }
        }
        let s = &mut self.surfaces[i];
        // Surfaces are made at the drawable's size and dropped when it resizes
        // (gl.rs fb_ensure); one of another size would make the copies below reach past it.
        if (s.mtl.width(), s.mtl.height()) != (w as u32, h as u32) {
            return None;
        }
        // The surface's previous copy must be done before GL draws into it again (normally
        // waited for already, outside the framebuffer's lock: see `pending`); waited for
        // without the presenter's lock, which other windows' presents need.
        let done = p.lock().ok().and_then(|p| p.completions());
        if let Some(done) = done
            && s.last > done.completed()
            && !done.wait(s.last, Duration::from_secs(1))
        {
            return None;
        }
        // SAFETY: the caller's contract (context current, src complete and large enough).
        unsafe { blit_flipped(src_fbo, attachment, s.fbo, w, h) };
        let (root, (sx, sy), hud) = match dest {
            Dest::Frame { root, origin, hud } => (root, origin, hud),
            Dest::Layer(layer, sync) => {
                // A winemac desktop window's Metal layer (no frame): the blit's flush orders
                // the copy after it; the layer's feed shows it.
                // the feed's slot is taken without the presenter's lock (gfx-v3b: a stalled
                // window's slot wait must not stall other windows' presents)
                let r = SurfacePresenter::present_layer_shared(p, &s.mtl, layer, sync);
                return match r {
                    Ok((n, wait)) => {
                        s.last = n;
                        self.next += 1;
                        Some(wait)
                    }
                    Err(e) => {
                        static ONCE: std::sync::Once = std::sync::Once::new();
                        ONCE.call_once(|| eprintln!("winemagic: GL layer present failed: {e}"));
                        None
                    }
                };
            }
        };
        let mut target = Target::Cpu;
        crate::with_window_frame(root, |fr| {
            target = fr.gpu_target(
                root,
                sx,
                sy,
                w as u32,
                h as u32,
                None,
                crate::SCALE_NONE,
                hud,
            );
        });
        let t = match target {
            Target::Gpu(t) => t,
            // (gpu_target never defers: only the Direct3D sink applies the headless frame cap)
            Target::Skip | Target::Defer(_) => return Some(FeedWait::none()),
            // (frames never hand out layers)
            Target::Cpu | Target::Layer(_) | Target::Both(..) | Target::Feed(_) => return None,
        };
        let r = p.lock().ok()?.present(&s.mtl, t);
        match r {
            Ok(n) => s.last = n,
            Err(e) => {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| eprintln!("winemagic: GL zero-copy present failed: {e}"));
                return None;
            }
        }
        self.next += 1;
        Some(FeedWait::none())
    }

    /// What the next [`Self::present`] waits for: the present count to reach and the count's
    /// handle (None: nothing to wait for). Lets a caller wait before taking the lock the
    /// present runs under.
    pub(crate) fn pending(&self) -> Option<(u64, Completions)> {
        let s = self.surfaces.get(self.next % SURFACES)?;
        let done = presenter()?.lock().ok()?.completions()?;
        (s.last > done.completed()).then_some((s.last, done))
    }

    /// Forget the surfaces, handing back their texture names (objects of the share group, for
    /// deletion by a context of it) and framebuffer names (the creating context's own).
    pub(crate) fn take(&mut self) -> (Vec<GLuint>, Vec<GLuint>) {
        self.surfaces.drain(..).map(|s| (s.tex, s.fbo)).unzip()
    }

    /// Deletes the GL objects (call with the framebuffer's context current).
    pub(crate) fn delete(&mut self) {
        for s in self.surfaces.drain(..) {
            // SAFETY: names from this context, which is current (caller).
            unsafe {
                glDeleteFramebuffers(1, &s.fbo);
                glDeleteTextures(1, &s.tex);
            }
        }
    }
}

impl Surface {
    /// A `w` x `h` IOSurface bound to a new GL rectangle texture + framebuffer in the
    /// current context, and wrapped as a Metal texture.
    fn new(device: &Device, w: u32, h: u32) -> Option<Surface> {
        let io = IoSurface::new_bgra(w, h).ok()?;
        // OpenGL is asked for a w x h texture over it below (Metal's own check is in
        // new_texture_iosurface)
        if !io.texture_fits(w, h, 4) {
            return None;
        }
        let mtl = device
            .new_texture_iosurface(&io, TextureUsage::SHADER_READ)
            .ok()?;
        let (mut tex, mut fbo) = (0, 0);
        // SAFETY: a context is current (caller of `present`); every binding changed is
        // restored; the IOSurface outlives the texture (both live in the Surface, and GL
        // retains the surface it is bound to).
        let ok = unsafe {
            let ctx = CGLGetCurrentContext();
            let (mut prev_tex, mut prev_draw) = (0, 0);
            glGetIntegerv(GL_TEXTURE_BINDING_RECTANGLE, &mut prev_tex);
            glGetIntegerv(GL_DRAW_FRAMEBUFFER_BINDING, &mut prev_draw);
            glGenTextures(1, &mut tex);
            glBindTexture(GL_TEXTURE_RECTANGLE, tex);
            let rc = CGLTexImageIOSurface2D(
                ctx,
                GL_TEXTURE_RECTANGLE,
                GL_RGBA,
                w as i32,
                h as i32,
                GL_BGRA,
                GL_UNSIGNED_INT_8_8_8_8_REV,
                io.raw(),
                0,
            );
            glBindTexture(GL_TEXTURE_RECTANGLE, prev_tex as GLuint);
            glGenFramebuffers(1, &mut fbo);
            glBindFramebuffer(GL_DRAW_FRAMEBUFFER, fbo);
            glFramebufferTexture2D(
                GL_DRAW_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_RECTANGLE,
                tex,
                0,
            );
            let complete = glCheckFramebufferStatus(GL_DRAW_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE;
            glBindFramebuffer(GL_DRAW_FRAMEBUFFER, prev_draw as GLuint);
            rc == 0 && complete
        };
        if !ok {
            // SAFETY: names just made in the current context.
            unsafe {
                glDeleteFramebuffers(1, &fbo);
                glDeleteTextures(1, &tex);
            }
            return None;
        }
        Some(Surface {
            mtl,
            _io: io,
            tex,
            fbo,
            last: 0,
        })
    }
}

/// Copies `w` x `h` pixels of attachment `attachment` of `src` into `dst` upside down
/// (GL's bottom-up rows become top-down ones, as the frame stores them), then flushes so
/// the GPU has the copy before Metal reads `dst`. The app's GL state is left as it was:
/// framebuffer bindings, `src`'s read buffer, scissor test and rasterizer discard (the
/// only state a blit depends on here).
///
/// # Safety
/// A context is current; `src` and `dst` are complete framebuffers of at least `w` x `h`.
unsafe fn blit_flipped(src: GLuint, attachment: u32, dst: GLuint, w: i32, h: i32) {
    // SAFETY: per the contract; every value read is restored below.
    unsafe {
        let (mut prev_read, mut prev_draw, mut prev_buf) = (0, 0, 0);
        glGetIntegerv(GL_READ_FRAMEBUFFER_BINDING, &mut prev_read);
        glGetIntegerv(GL_DRAW_FRAMEBUFFER_BINDING, &mut prev_draw);
        let scissor = glIsEnabled(GL_SCISSOR_TEST) != 0;
        let discard = glIsEnabled(GL_RASTERIZER_DISCARD) != 0;
        if scissor {
            glDisable(GL_SCISSOR_TEST);
        }
        if discard {
            glDisable(GL_RASTERIZER_DISCARD);
        }
        glBindFramebuffer(GL_READ_FRAMEBUFFER, src);
        glGetIntegerv(GL_READ_BUFFER, &mut prev_buf);
        glReadBuffer(GL_COLOR_ATTACHMENT0 + attachment);
        glBindFramebuffer(GL_DRAW_FRAMEBUFFER, dst);
        glBlitFramebuffer(0, 0, w, h, 0, h, w, 0, GL_COLOR_BUFFER_BIT, GL_NEAREST);
        glReadBuffer(prev_buf as GLenum);
        glBindFramebuffer(GL_READ_FRAMEBUFFER, prev_read as GLuint);
        glBindFramebuffer(GL_DRAW_FRAMEBUFFER, prev_draw as GLuint);
        if scissor {
            glEnable(GL_SCISSOR_TEST);
        }
        if discard {
            glEnable(GL_RASTERIZER_DISCARD);
        }
        glFlush();
    }
}

#[cfg(test)]
#[path = "glpresent_tests.rs"]
mod tests;
