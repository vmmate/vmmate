//! Native tests of the zero-copy GL present (a real CGL context and Metal device; no
//! Wine). check.sh runs them on arm64 and on x86_64 (Rosetta, as winemagic.so runs).

use super::*;
use crate::gl::{vmm_gl_context_create, vmm_gl_fb_ensure, vmm_gl_make_current, vmm_gl_present};
use std::sync::Arc;

unsafe extern "C" {
    fn glClearColor(r: f32, g: f32, b: f32, a: f32);
    fn glClear(mask: u32);
    fn glScissor(x: i32, y: i32, w: i32, h: i32);
    fn glViewport(x: i32, y: i32, w: i32, h: i32);
    fn glCreateShader(ty: GLenum) -> GLuint;
    fn glShaderSource(s: GLuint, n: i32, src: *const *const u8, len: *const i32);
    fn glCompileShader(s: GLuint);
    fn glCreateProgram() -> GLuint;
    fn glAttachShader(p: GLuint, s: GLuint);
    fn glLinkProgram(p: GLuint);
    fn glUseProgram(p: GLuint);
    fn glGetUniformLocation(p: GLuint, name: *const u8) -> GLint;
    fn glUniform4f(loc: GLint, a: f32, b: f32, c: f32, d: f32);
    fn glGenVertexArrays(n: i32, ids: *mut GLuint);
    fn glBindVertexArray(id: GLuint);
    fn glDrawArrays(mode: GLenum, first: i32, count: i32);
    fn glReadBuffer(mode: GLenum);
}

const GL_FRAMEBUFFER: GLenum = 0x8D40;

/// A frame for `root` in a private directory, registered as this process's own.
struct TestFrame {
    dir: std::path::PathBuf,
    root: u64,
    /// A hung test ends in seconds.
    _watchdog: crate::testguard::Watchdog,
}

impl TestFrame {
    fn new(root: u64, w: u32, h: u32) -> TestFrame {
        let dir = std::env::temp_dir().join(format!("vmm-glp-{}-{root:x}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = crate::Frame::create(&dir, root, w, h).unwrap();
        crate::registry()
            .lock()
            .unwrap()
            .insert(root, Arc::new(Mutex::new(f)));
        TestFrame {
            dir,
            root,
            _watchdog: crate::testguard::watchdog(
                std::thread::current().name().unwrap_or("glpresent test"),
                120,
            ),
        }
    }

    /// RGB of frame pixel (x, y).
    fn px(&self, x: usize, y: usize) -> [u8; 3] {
        let s = crate::read(&self.dir, self.root).unwrap();
        let i = (y * s.width as usize + x) * 3;
        [s.rgb[i], s.rgb[i + 1], s.rgb[i + 2]]
    }
}

impl Drop for TestFrame {
    fn drop(&mut self) {
        crate::registry().lock().unwrap().remove(&self.root);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A program whose fragments take long (a dependent loop) and come out exactly
/// `uniform vec4 color`.
///
/// # Safety
/// A 4.1 core context is current.
unsafe fn slow_program() -> (GLuint, GLint) {
    let vs = b"#version 330\nvoid main(){vec2 p=vec2(float(gl_VertexID&1),float(gl_VertexID>>1))*2.0-1.0;gl_Position=vec4(p,0.0,1.0);}\0";
    let fs = b"#version 330\nuniform vec4 color;out vec4 o;void main(){float a=gl_FragCoord.x;for(int i=0;i<20000;i++){a=sin(a)*1.0001+0.5;}o=color;if(a>1e30)o=vec4(0.0);}\0";
    // SAFETY: per the contract; sources are NUL-terminated.
    unsafe {
        let p = glCreateProgram();
        for (ty, src) in [(0x8B31u32, &vs[..]), (0x8B30, &fs[..])] {
            let s = glCreateShader(ty);
            let ptr = src.as_ptr();
            glShaderSource(s, 1, &ptr, std::ptr::null());
            glCompileShader(s);
            glAttachShader(p, s);
        }
        glLinkProgram(p);
        (p, glGetUniformLocation(p, c"color".as_ptr().cast()))
    }
}

/// GL renders, the present is a GPU copy into the frame (no readback), top-down, at the
/// client origin; the app's GL state is untouched; and Metal's copy sees every GL draw
/// before it even when that draw is slow (nothing but glFlush orders them).
/// Tests that present through the process's one GL presenter (its present numbers are
/// shared) run one at a time.
static PRESENTER: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn gl_presents_are_zero_copy_top_down_and_ordered_after_gl_draws() {
    vmmate_gpulock::gpu_test_guard!();
    let _one = PRESENTER.lock().unwrap_or_else(|e| e.into_inner());
    let (w, h) = (256, 128);
    // SAFETY: no share context.
    let ctx = unsafe { vmm_gl_context_create(1, std::ptr::null_mut()) };
    assert!(!ctx.is_null(), "no accelerated CGL context");
    // SAFETY: ctx is ours.
    assert_eq!(unsafe { vmm_gl_make_current(ctx) }, 1);
    let mut slot = std::ptr::null_mut();
    // SAFETY: ctx is current; slot is a valid out-pointer.
    let fbo = unsafe { vmm_gl_fb_ensure(&mut slot, w, h, ctx, 1) };
    assert_ne!(fbo, 0);
    let root = 0x5a_0000;
    let frame = TestFrame::new(root, 320, 200);
    let p = presenter().expect("Metal device");
    // Present numbers are the process presenter's: another test's presents (all complete by
    // now: those tests wait for theirs) came before this one's.
    std::thread::sleep(Duration::from_millis(50));
    let base = p.lock().unwrap().completed();
    // SAFETY: context current; GL names from this context; slot from vmm_gl_fb_ensure.
    unsafe {
        glBindFramebuffer(GL_FRAMEBUFFER, fbo);
        glViewport(0, 0, w, h);
        // Top half (GL y >= h/2) red, bottom half green.
        glClearColor(0.0, 1.0, 0.0, 1.0);
        glClear(GL_COLOR_BUFFER_BIT);
        glEnable(GL_SCISSOR_TEST);
        glScissor(0, h / 2, w, h / 2);
        glClearColor(1.0, 0.0, 0.0, 1.0);
        glClear(GL_COLOR_BUFFER_BIT);
        vmm_gl_present(slot, root, 10, 20, 0);
        assert_eq!(glIsEnabled(GL_SCISSOR_TEST), 1, "scissor test restored");
        let mut bound = 0;
        glGetIntegerv(GL_DRAW_FRAMEBUFFER_BINDING, &mut bound);
        assert_eq!(bound as GLuint, fbo, "draw framebuffer restored");
        glDisable(GL_SCISSOR_TEST);
    }
    assert_eq!(
        crate::gl::tests::fb_of(slot).readback_len(),
        0,
        "presented without a readback"
    );
    assert!(
        p.lock()
            .unwrap()
            .wait_completed(base + 1, Duration::from_secs(5))
    );
    assert_eq!(frame.px(10, 20), [255, 0, 0], "frame row 0 is GL's top row");
    assert_eq!(frame.px(10 + 255, 20 + 127), [0, 255, 0]);
    assert_eq!(
        frame.px(9, 20),
        [0, 0, 0],
        "outside the client area untouched"
    );

    // A slow draw right before each present: the copy must still see it.
    // SAFETY: context current.
    let (prog, loc) = unsafe { slow_program() };
    let mut vao = 0;
    // SAFETY: context current.
    unsafe {
        glGenVertexArrays(1, &mut vao);
        glBindVertexArray(vao);
        glUseProgram(prog);
    }
    let colors = [
        [1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0],
        [0.0, 1.0, 0.0],
        [1.0, 1.0, 0.0],
    ];
    for k in 0..24u64 {
        let c = colors[k as usize % colors.len()];
        // SAFETY: as above.
        unsafe {
            glBindFramebuffer(GL_FRAMEBUFFER, fbo);
            glUniform4f(loc, c[0], c[1], c[2], 1.0);
            glDrawArrays(0x0005, 0, 4);
            vmm_gl_present(slot, root, 10, 20, 0);
        }
        let want = c.map(|v| (v * 255.0) as u8);
        assert!(
            p.lock()
                .unwrap()
                .wait_completed(base + k + 2, Duration::from_secs(5))
        );
        for (x, y) in [(10, 20), (265, 20), (138, 84), (265, 147)] {
            assert_eq!(frame.px(x, y), want, "present {k} at ({x}, {y})");
        }
    }
    // The window grows: new present surfaces of the new size, still zero-copy.
    // SAFETY: ctx is current; slot from vmm_gl_fb_ensure.
    let fbo2 = unsafe { vmm_gl_fb_ensure(&mut slot, 300, 150, ctx, 1) };
    assert_ne!(fbo2, 0);
    // SAFETY: context current.
    unsafe {
        glUseProgram(0);
        glBindFramebuffer(GL_FRAMEBUFFER, fbo2);
        glViewport(0, 0, 300, 150);
        glClearColor(0.0, 0.0, 1.0, 1.0);
        glClear(GL_COLOR_BUFFER_BIT);
        vmm_gl_present(slot, root, 10, 20, 0);
    }
    assert_eq!(
        crate::gl::tests::fb_of(slot).readback_len(),
        0,
        "a grown drawable still presents without a readback"
    );
    assert!(
        p.lock()
            .unwrap()
            .wait_completed(base + 26, Duration::from_secs(5))
    );
    assert_eq!(frame.px(10 + 299, 20 + 149), [0, 0, 255]);
    // SAFETY: clears the current context.
    assert_eq!(unsafe { vmm_gl_make_current(std::ptr::null_mut()) }, 1);
}

/// gfx-v1b re-review: a single-buffered drawable on a desktop window's layer presents at
/// glFlush, at most once per refresh; a flush right after a present is not lost: the
/// deferred-flush thread shows it within two refreshes, with no further GL call.
#[test]
fn coalesced_flush_right_after_a_present_still_shows() {
    vmmate_gpulock::gpu_test_guard!();
    let _one = PRESENTER.lock().unwrap_or_else(|e| e.into_inner());
    unsafe extern "C" {
        fn glFlush();
    }
    const HWND: u64 = 0x007e_57f1;
    let (w, h) = (16, 8);
    let _pool = vmmate_metal::Pool::new();
    let dev = Device::system_default().expect("Metal device");
    let layer = vmmate_metal::MetalLayer::new_offscreen().expect("layer");
    // SAFETY: a live CAMetalLayer; registered as a desktop window's layer (opens its feed).
    let registered = unsafe { crate::gpu::vmm_gpu_window_layer(HWND, layer.raw()) };
    assert_eq!(registered, 1);
    let layer = crate::gpu::window_layer(HWND).expect("registered");
    let feed = vmmate_gpu::layer_feed(&layer).expect("feed");
    // SAFETY: as in the tests above: one context, current for every GL call.
    unsafe {
        let ctx = vmm_gl_context_create(1, std::ptr::null_mut());
        assert_eq!(vmm_gl_make_current(ctx), 1);
        let mut slot = std::ptr::null_mut();
        let fbo = vmm_gl_fb_ensure(&mut slot, w, h, ctx, 0); // single-buffered
        assert_ne!(fbo, 0);
        glBindFramebuffer(GL_FRAMEBUFFER, fbo);
        let present = |r: f32, g: f32| {
            glClearColor(r, g, 0.0, 1.0);
            glClear(0x4000);
            glFlush();
            vmm_gl_present(slot, HWND, 0, 0, 0);
        };
        present(0.0, 1.0); // green: out now
        let first = feed.posted();
        assert!(first >= 1, "the first flush presents at once");
        present(1.0, 0.0); // red, within the refresh: deferred
        assert_eq!(feed.posted(), first, "coalesced");
        std::thread::sleep(2 * crate::glpresent::FLUSH_INTERVAL + Duration::from_millis(2));
        assert_eq!(
            feed.posted(),
            first + 1,
            "the deferred flush went out within 2 refreshes"
        );
        let img = feed.last_image().expect("image");
        let buf = dev.new_buffer((w * h * 4) as usize).unwrap();
        let q = dev.new_queue().unwrap();
        // the slot's copy completes before anything later on the feed's queues: wait for it
        // through the taken image's draw (the feed waits for the copy before drawing)
        feed.wait_taken(first + 1, Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(20));
        let mut cb = q.command_buffer();
        cb.blit()
            .copy_texture_to_buffer(
                &img,
                0,
                0,
                (0, 0, w as u32, h as u32),
                &buf,
                0,
                (w * 4) as usize,
            )
            .unwrap();
        cb.commit();
        cb.wait().unwrap();
        let mut px = vec![0u8; (w * h * 4) as usize];
        buf.read(0, &mut px).unwrap();
        assert_eq!(&px[..4], &[0, 0, 255, 255], "red (BGRA) shown");
        glBindFramebuffer(GL_FRAMEBUFFER, 0);
        crate::gl::vmm_gl_fb_free(slot, 1);
        assert_eq!(vmm_gl_make_current(std::ptr::null_mut()), 1);
        crate::gl::vmm_gl_context_destroy(ctx);
    }
    // SAFETY: null releases the window's layer (and its feed).
    unsafe { crate::gpu::vmm_gpu_window_layer(HWND, std::ptr::null_mut()) };
    assert!(!vmmate_gpu::has_layer_feed(&layer));
}

/// Tests force `VMMATE_GL_ZEROBLIT` (0: the environment's, 1: off, 2: on) while they hold
/// [`PRESENTER`]; only presents into a window layer look at it.
static FORCE_ZERO_BLIT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

pub(super) fn force_zero_blit() -> Option<bool> {
    match FORCE_ZERO_BLIT.load(std::sync::atomic::Ordering::Relaxed) {
        1 => Some(false),
        2 => Some(true),
        _ => None,
    }
}

/// Puts the switch back when a test ends (also when it fails).
struct ForceZeroBlit;

impl ForceZeroBlit {
    fn set(on: bool) -> ForceZeroBlit {
        FORCE_ZERO_BLIT.store(1 + u8::from(on), std::sync::atomic::Ordering::Relaxed);
        ForceZeroBlit
    }
}

impl Drop for ForceZeroBlit {
    fn drop(&mut self) {
        FORCE_ZERO_BLIT.store(0, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The BGRA bytes of `t`, top row first.
fn read_texture(dev: &Device, t: &vmmate_metal::Texture) -> Vec<u8> {
    let (w, h) = (t.width(), t.height());
    let buf = dev.new_buffer((w * h * 4) as usize).unwrap();
    let q = dev.new_queue().unwrap();
    let mut cb = q.command_buffer();
    cb.blit()
        .copy_texture_to_buffer(t, 0, 0, (0, 0, w, h), &buf, 0, (w * 4) as usize)
        .unwrap();
    cb.commit();
    cb.wait().unwrap();
    let mut px = vec![0u8; (w * h * 4) as usize];
    buf.read(0, &mut px).unwrap();
    px
}

/// What the window showed for the feed's newest image (its draw, captured), waited for.
fn shown(feed: &vmmate_gpu::LayerFeed, dev: &Device) -> Vec<u8> {
    let want = feed.posted();
    let t0 = std::time::Instant::now();
    loop {
        if let Some((n, tex)) = feed.captured(Duration::from_secs(2))
            && n >= want
        {
            return read_texture(dev, &tex);
        }
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "image {want} never drawn"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The BGRA pixel at (x, y) of a `w`-wide top-down image.
fn bgra(px: &[u8], w: usize, (x, y): (usize, usize)) -> [u8; 4] {
    let i = (y * w + x) * 4;
    [px[i], px[i + 1], px[i + 2], px[i + 3]]
}

/// GP2 (`VMMATE_GL_ZEROBLIT=1`): a double-buffered drawable on a desktop window's layer
/// presents with no copy (no feed slot of its own, no readback): the feed draws the
/// drawable's own IOSurfaces, the right way up, and each draw sees every GL draw before the
/// present even when that draw is slow (only glFlush orders them). With the
/// switch off the same window takes the copy (one feed slot). A resize makes a new chain and
/// the old surfaces leave the feed.
#[test]
fn zero_blit_layer_presents_copy_nothing_and_follow_slow_gl_draws() {
    vmmate_gpulock::gpu_test_guard!();
    let _one = PRESENTER.lock().unwrap_or_else(|e| e.into_inner());
    let _watchdog = crate::testguard::watchdog("zero-blit test", 120);
    const HWND: u64 = 0x007e_57f2;
    let (w, h) = (64, 32);
    let _pool = vmmate_metal::Pool::new();
    let dev = Device::system_default().expect("Metal device");
    let layer = vmmate_metal::MetalLayer::new_offscreen().expect("layer");
    // SAFETY: a live CAMetalLayer; registered as a desktop window's layer (opens its feed).
    let registered = unsafe { crate::gpu::vmm_gpu_window_layer(HWND, layer.raw()) };
    assert_eq!(registered, 1);
    let layer = crate::gpu::window_layer(HWND).expect("registered");
    let feed = vmmate_gpu::layer_feed(&layer).expect("feed");
    feed.capture_draws(true);
    // SAFETY: one context, current for every GL call below; slot from vmm_gl_fb_ensure.
    unsafe {
        let ctx = vmm_gl_context_create(1, std::ptr::null_mut());
        assert!(!ctx.is_null(), "no accelerated CGL context");
        assert_eq!(vmm_gl_make_current(ctx), 1);
        let mut slot = std::ptr::null_mut();
        let fbo = vmm_gl_fb_ensure(&mut slot, w, h, ctx, 1);
        assert_ne!(fbo, 0);
        let halves = |top: [f32; 3], bottom: [f32; 3]| {
            glBindFramebuffer(GL_FRAMEBUFFER, fbo);
            glViewport(0, 0, w, h);
            glClearColor(bottom[0], bottom[1], bottom[2], 1.0);
            glClear(GL_COLOR_BUFFER_BIT);
            glEnable(GL_SCISSOR_TEST);
            glScissor(0, h / 2, w, h / 2);
            glClearColor(top[0], top[1], top[2], 1.0);
            glClear(GL_COLOR_BUFFER_BIT);
            glDisable(GL_SCISSOR_TEST);
        };
        let (wu, hu) = (w as usize, h as usize);
        {
            let _off = ForceZeroBlit::set(false);
            halves([0.0, 0.0, 1.0], [1.0, 1.0, 0.0]);
            vmm_gl_present(slot, HWND, 0, 0, 1);
            let px = shown(&feed, &dev);
            assert_eq!(bgra(&px, wu, (0, 0)), [255, 0, 0, 255], "copy: blue top");
            assert_eq!(feed.external_slots(), 0, "switch off: copied, not posted");
            assert_eq!(feed.slots(), 1, "switch off: one copy slot");
        }
        let _on = ForceZeroBlit::set(true);
        // GL's top half red, bottom green: the window's top row is GL's top row
        halves([1.0, 0.0, 0.0], [0.0, 1.0, 0.0]);
        vmm_gl_present(slot, HWND, 0, 0, 1);
        let px = shown(&feed, &dev);
        assert_eq!(bgra(&px, wu, (0, 0)), [0, 0, 255, 255], "red top row");
        assert_eq!(
            bgra(&px, wu, (wu - 1, hu - 1)),
            [0, 255, 0, 255],
            "green bottom row"
        );
        let mut bound = 0;
        glGetIntegerv(GL_DRAW_FRAMEBUFFER_BINDING, &mut bound);
        assert_eq!(
            bound as GLuint, fbo,
            "the app's draw framebuffer is still the drawable's"
        );
        // A slow draw right before each present: the feed's draw must still see it.
        let (prog, loc) = slow_program();
        let mut vao = 0;
        glGenVertexArrays(1, &mut vao);
        glBindVertexArray(vao);
        glUseProgram(prog);
        let colors = [
            [1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0],
            [0.0, 1.0, 0.0],
            [1.0, 1.0, 0.0],
        ];
        for k in 0..12usize {
            let c = colors[k % colors.len()];
            glBindFramebuffer(GL_FRAMEBUFFER, fbo);
            glUniform4f(loc, c[0], c[1], c[2], 1.0);
            glDrawArrays(0x0005, 0, 4);
            vmm_gl_present(slot, HWND, 0, 0, 1);
            let want = [c[2], c[1], c[0]].map(|v| (v * 255.0) as u8);
            let px = shown(&feed, &dev);
            for p in [(0, 0), (wu - 1, 0), (wu / 2, hu / 2), (wu - 1, hu - 1)] {
                assert_eq!(bgra(&px, wu, p)[..3], want, "present {k} at {p:?}");
            }
        }
        assert_eq!(
            crate::gl::tests::fb_of(slot).readback_len(),
            0,
            "zero-blit: no readback"
        );
        assert_eq!(
            feed.external_slots(),
            3,
            "the drawable's chain of 3 surfaces"
        );
        assert_eq!(
            feed.slots(),
            4,
            "and the one copy slot of the switched-off present"
        );
        // The window grows: a new chain, the old surfaces retired (their textures dropped once
        // the feed is done with them).
        glUseProgram(0);
        let fbo2 = vmm_gl_fb_ensure(&mut slot, 80, 40, ctx, 1);
        assert_ne!(fbo2, 0);
        for k in 0..3 {
            glBindFramebuffer(GL_FRAMEBUFFER, fbo2);
            glViewport(0, 0, 80, 40);
            glClearColor(0.0, 0.0, 1.0, 1.0);
            glClear(GL_COLOR_BUFFER_BIT);
            vmm_gl_present(slot, HWND, 0, 0, 1);
            let px = shown(&feed, &dev);
            assert_eq!(px.len(), 80 * 40 * 4, "present {k} after the resize");
            assert_eq!(bgra(&px, 80, (79, 39)), [255, 0, 0, 255]);
        }
        assert_eq!(feed.external_slots(), 3, "only the new chain is held");
        assert!(
            feed.slots() <= 6,
            "retired slots are reused: {}",
            feed.slots()
        );
        // Unpaced (interval 0) presents back to back, nothing waited for between them: the
        // chain's own waits keep every surface consistent; the last one shows, mid-grey
        // exactly as stored (no colour conversion on the way).
        for k in 0..16 {
            glBindFramebuffer(GL_FRAMEBUFFER, fbo2);
            let v = if k == 15 { 0.5 } else { (k % 2) as f32 };
            glClearColor(v, v, v, 1.0);
            glClear(GL_COLOR_BUFFER_BIT);
            vmm_gl_present(slot, HWND, 0, 0, 0);
        }
        let px = shown(&feed, &dev);
        for p in [(0, 0), (79, 39)] {
            let c = bgra(&px, 80, p);
            assert!(
                c[..3].iter().all(|&v| v.abs_diff(128) <= 1),
                "the last unpaced present at {p:?}: {c:?}"
            );
        }
        glBindFramebuffer(GL_FRAMEBUFFER, 0);
        crate::gl::vmm_gl_fb_free(slot, 1);
        assert!(
            feed.external_slots() <= 2,
            "a freed drawable leaves the feed but for the images still shown: {}",
            feed.external_slots()
        );
        // A multisampled drawable (4 samples): resolved into the back surface, then posted;
        // the right way up on every present as the chain rotates.
        let mut ms = std::ptr::null_mut();
        let fbo3 = vmm_gl_fb_ensure(&mut ms, w, h, ctx, (4 << 8) | 1);
        assert_ne!(fbo3, 0);
        let want = |c: [f32; 3]| [c[2], c[1], c[0]].map(|v| (v * 255.0) as u8);
        for k in 0..5 {
            let (top, bottom) = if k % 2 == 0 {
                ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0])
            } else {
                ([0.0, 0.0, 1.0], [1.0, 1.0, 0.0])
            };
            glBindFramebuffer(GL_FRAMEBUFFER, fbo3);
            glViewport(0, 0, w, h);
            glClearColor(bottom[0], bottom[1], bottom[2], 1.0);
            glClear(GL_COLOR_BUFFER_BIT);
            glEnable(GL_SCISSOR_TEST);
            glScissor(0, h / 2, w, h / 2);
            glClearColor(top[0], top[1], top[2], 1.0);
            glClear(GL_COLOR_BUFFER_BIT);
            glDisable(GL_SCISSOR_TEST);
            vmm_gl_present(ms, HWND, 0, 0, 1);
            let px = shown(&feed, &dev);
            assert_eq!(
                bgra(&px, wu, (0, 0))[..3],
                want(top),
                "MSAA present {k}: top"
            );
            assert_eq!(
                bgra(&px, wu, (wu - 1, hu - 1))[..3],
                want(bottom),
                "MSAA present {k}: bottom"
            );
            // A read of the front buffer: the image just presented, read as it is
            // from its surface, not the never-presented front samples resolved over it.
            glReadBuffer(0x8CE0);
            let mut front = [0u8; 4];
            crate::gl::read_pixels(0, h - 1, 1, 1, 0x80E1, 0x8367, front.as_mut_ptr().cast());
            glReadBuffer(0x8CE1);
            assert_eq!(
                front[..3],
                want(top),
                "MSAA present {k}: the front buffer reads it"
            );
            let again = shown(&feed, &dev);
            assert_eq!(
                bgra(&again, wu, (0, 0))[..3],
                want(top),
                "the front read left it shown"
            );
        }
        assert_eq!(
            crate::gl::tests::fb_of(ms).readback_len(),
            0,
            "MSAA: no readback"
        );
        glBindFramebuffer(GL_FRAMEBUFFER, 0);
        crate::gl::vmm_gl_fb_free(ms, 1);
        assert_eq!(vmm_gl_make_current(std::ptr::null_mut()), 1);
        crate::gl::vmm_gl_context_destroy(ctx);
    }
    feed.capture_draws(false);
    drop(feed);
    // SAFETY: null releases the window's layer (and its feed).
    unsafe { crate::gpu::vmm_gpu_window_layer(HWND, std::ptr::null_mut()) };
    assert!(!vmmate_gpu::has_layer_feed(&layer));
}

/// GP2 with a second context on the drawable: on the same thread the chain goes on
/// (each context's attachments follow the rotation); while another context is current on the
/// drawable on another thread, presents copy (it may be drawing into the back surface); a
/// context current on another thread on another drawable changes nothing.
#[test]
fn zero_blit_with_a_second_context() {
    vmmate_gpulock::gpu_test_guard!();
    let _one = PRESENTER.lock().unwrap_or_else(|e| e.into_inner());
    let _watchdog = crate::testguard::watchdog("zero-blit two contexts", 120);
    let _on = ForceZeroBlit::set(true);
    const HWND: u64 = 0x007e_57f3;
    let (w, h) = (32, 16);
    let _pool = vmmate_metal::Pool::new();
    let dev = Device::system_default().expect("Metal device");
    let layer = vmmate_metal::MetalLayer::new_offscreen().expect("layer");
    // SAFETY: a live CAMetalLayer; registered as a desktop window's layer (opens its feed).
    let registered = unsafe { crate::gpu::vmm_gpu_window_layer(HWND, layer.raw()) };
    assert_eq!(registered, 1);
    let layer = crate::gpu::window_layer(HWND).expect("registered");
    let feed = vmmate_gpu::layer_feed(&layer).expect("feed");
    feed.capture_draws(true);
    let rot = |slot| crate::gl::tests::fb_of(slot).chain_rot();
    // SAFETY: each context is current on its thread for the GL calls made with it; slots
    // come from vmm_gl_fb_ensure.
    unsafe {
        let a = vmm_gl_context_create(1, std::ptr::null_mut());
        let b = vmm_gl_context_create(1, std::ptr::null_mut());
        assert!(!a.is_null() && !b.is_null(), "no accelerated CGL context");
        let mut slot = std::ptr::null_mut();
        let draw = |ctx, slot: &mut *mut std::ffi::c_void, c: [f32; 3]| {
            assert_eq!(vmm_gl_make_current(ctx), 1);
            let fbo = vmm_gl_fb_ensure(slot, w, h, ctx, 1);
            assert_ne!(fbo, 0);
            glBindFramebuffer(GL_FRAMEBUFFER, fbo);
            glViewport(0, 0, w, h);
            glClearColor(c[0], c[1], c[2], 1.0);
            glClear(GL_COLOR_BUFFER_BIT);
            vmm_gl_present(*slot, HWND, 0, 0, 1);
            let px = shown(&feed, &dev);
            assert_eq!(
                bgra(&px, w as usize, (w as usize - 1, 0))[..3],
                [c[2], c[1], c[0]].map(|v| (v * 255.0) as u8),
                "shown"
            );
        };
        let colours = [
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 0.0, 1.0],
            [1.0, 1.0, 0.0],
        ];
        let mut last = None;
        for (k, c) in colours.iter().enumerate() {
            draw(if k % 2 == 0 { a } else { b }, &mut slot, *c);
            let r = rot(slot);
            assert!(
                r.is_some() && r != last,
                "present {k} rotated the chain: {r:?}"
            );
            last = r;
        }
        assert_eq!(feed.slots(), 3, "no copy slot: every present zero-blit");
        let addr = slot as usize;
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let other = std::thread::spawn(move || {
            let c = vmm_gl_context_create(1, std::ptr::null_mut());
            assert_eq!(vmm_gl_make_current(c), 1);
            let mut s = addr as *mut std::ffi::c_void;
            assert_ne!(vmm_gl_fb_ensure(&mut s, w, h, c, 1), 0);
            ready_tx.send(()).unwrap();
            go_rx.recv().unwrap();
            assert_eq!(vmm_gl_make_current(std::ptr::null_mut()), 1);
            crate::gl::vmm_gl_context_destroy(c);
        });
        ready_rx.recv().unwrap();
        let before = rot(slot);
        draw(a, &mut slot, [1.0, 0.0, 1.0]);
        assert_eq!(
            rot(slot),
            before,
            "another thread's context on it: copied, no rotation"
        );
        go_tx.send(()).unwrap();
        other.join().unwrap();
        draw(a, &mut slot, [0.0, 1.0, 1.0]);
        assert_ne!(rot(slot), before, "zero-blit again once it is gone");
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let other = std::thread::spawn(move || {
            let c = vmm_gl_context_create(1, std::ptr::null_mut());
            assert_eq!(vmm_gl_make_current(c), 1);
            let mut s = std::ptr::null_mut();
            assert_ne!(vmm_gl_fb_ensure(&mut s, w, h, c, 1), 0);
            ready_tx.send(()).unwrap();
            go_rx.recv().unwrap();
            crate::gl::vmm_gl_fb_free(s, 1);
            assert_eq!(vmm_gl_make_current(std::ptr::null_mut()), 1);
            crate::gl::vmm_gl_context_destroy(c);
        });
        ready_rx.recv().unwrap();
        let before = rot(slot);
        draw(a, &mut slot, [1.0, 1.0, 1.0]);
        assert_ne!(
            rot(slot),
            before,
            "a context on another drawable: still zero-blit"
        );
        go_tx.send(()).unwrap();
        other.join().unwrap();
        assert_eq!(vmm_gl_make_current(a), 1);
        glBindFramebuffer(GL_FRAMEBUFFER, 0);
        crate::gl::vmm_gl_fb_free(slot, 1);
        assert_eq!(vmm_gl_make_current(std::ptr::null_mut()), 1);
        crate::gl::vmm_gl_context_destroy(a);
        crate::gl::vmm_gl_context_destroy(b);
    }
    feed.capture_draws(false);
    drop(feed);
    // SAFETY: null releases the window's layer (and its feed).
    unsafe { crate::gpu::vmm_gpu_window_layer(HWND, std::ptr::null_mut()) };
}

/// FL1: zero-blit presents are on by default; `0` is the kill switch.
#[test]
fn zero_blit_is_on_by_default() {
    assert!(zero_blit_switch(None));
    assert!(zero_blit_switch(Some("1")));
    assert!(!zero_blit_switch(Some("0")));
}
