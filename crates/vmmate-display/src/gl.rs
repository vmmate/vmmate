//! Off-screen OpenGL for winemagic: windowless CGL contexts on the Apple GPU, framebuffer
//! objects standing in for each window's default framebuffer (Wine's opengl32 redirects
//! framebuffer 0 to `draw_fbo`/`read_fbo`), and presentation into the window's frame.
//! GL apps run headless and their pixels land in the same frame as GDI drawing, so agent
//! screenshots stay a memory read.
//!
//! Present is zero-copy where it can be (`glpresent`: GL blits into an IOSurface, Metal
//! copies that into the frame; the CPU touches no pixel) and a `glReadPixels` readback
//! otherwise. SwapBuffers with a swap interval > 0 is paced to the virtual display's
//! refresh (`pace`), like a vsynced swap on Windows (Wine's default interval is 1).

use std::ffi::c_void;

type CGLContextObj = *mut c_void;
type CGLPixelFormatObj = *mut c_void;
type GLuint = u32;
type GLenum = u32;
type GLint = i32;

#[link(name = "OpenGL", kind = "framework")]
unsafe extern "C" {
    fn CGLChoosePixelFormat(attrs: *const i32, pix: *mut CGLPixelFormatObj, npix: *mut i32) -> i32;
    fn CGLDestroyPixelFormat(pix: CGLPixelFormatObj) -> i32;
    fn CGLCreateContext(
        pix: CGLPixelFormatObj,
        share: CGLContextObj,
        ctx: *mut CGLContextObj,
    ) -> i32;
    fn CGLDestroyContext(ctx: CGLContextObj) -> i32;
    fn CGLSetCurrentContext(ctx: CGLContextObj) -> i32;
    fn glGenFramebuffers(n: i32, ids: *mut GLuint);
    fn glDeleteFramebuffers(n: i32, ids: *const GLuint);
    fn glBindFramebuffer(target: GLenum, fb: GLuint);
    fn glGenRenderbuffers(n: i32, ids: *mut GLuint);
    fn glDeleteRenderbuffers(n: i32, ids: *const GLuint);
    fn glBindRenderbuffer(target: GLenum, rb: GLuint);
    fn glRenderbufferStorage(target: GLenum, fmt: GLenum, w: i32, h: i32);
    fn glRenderbufferStorageMultisample(target: GLenum, samples: i32, fmt: GLenum, w: i32, h: i32);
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
    fn glIsEnabled(cap: GLenum) -> u8;
    fn glEnable(cap: GLenum);
    fn glDisable(cap: GLenum);
    fn glFramebufferRenderbuffer(target: GLenum, attach: GLenum, rbtarget: GLenum, rb: GLuint);
    fn glCheckFramebufferStatus(target: GLenum) -> GLenum;
    fn glGetIntegerv(pname: GLenum, out: *mut GLint);
    fn glReadBuffer(mode: GLenum);
    fn glDrawBuffer(mode: GLenum);
    fn glPixelStorei(pname: GLenum, v: GLint);
    fn glReadPixels(x: i32, y: i32, w: i32, h: i32, fmt: GLenum, ty: GLenum, out: *mut c_void);
    fn glCopyTexSubImage2D(
        target: GLenum,
        level: GLint,
        xoff: i32,
        yoff: i32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    );
    fn glCopyTexSubImage3D(
        target: GLenum,
        level: GLint,
        xoff: i32,
        yoff: i32,
        zoff: i32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    );
    fn glCopyTexImage1D(
        target: GLenum,
        level: GLint,
        internal: GLenum,
        x: i32,
        y: i32,
        w: i32,
        border: GLint,
    );
    fn glCopyTexSubImage1D(target: GLenum, level: GLint, xoff: i32, x: i32, y: i32, w: i32);
    fn glBeginConditionalRender(id: GLuint, mode: GLenum);
    fn glEndConditionalRender();
    fn glCopyTexImage2D(
        target: GLenum,
        level: GLint,
        internal: GLenum,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        border: GLint,
    );
}

const PFA_ACCELERATED: i32 = 73;
const PFA_COLOR_SIZE: i32 = 8;
const PFA_ALPHA_SIZE: i32 = 11;
const PFA_DEPTH_SIZE: i32 = 12;
const PFA_STENCIL_SIZE: i32 = 13;
const PFA_PROFILE: i32 = 99;
const PROFILE_LEGACY: i32 = 0x1000;
const PROFILE_GL4_CORE: i32 = 0x4100;

const GL_FRAMEBUFFER: GLenum = 0x8D40;
const GL_READ_FRAMEBUFFER: GLenum = 0x8CA8;
const GL_DRAW_FRAMEBUFFER: GLenum = 0x8CA9;
const GL_READ_FRAMEBUFFER_BINDING: GLenum = 0x8CAA;
const GL_RENDERBUFFER: GLenum = 0x8D41;
const GL_RENDERBUFFER_BINDING: GLenum = 0x8CA7;
const GL_FRAMEBUFFER_BINDING: GLenum = 0x8CA6;
const GL_READ_BUFFER: GLenum = 0x0C02;
const GL_RGBA8: GLenum = 0x8058;
const GL_DEPTH24_STENCIL8: GLenum = 0x88F0;
const GL_COLOR_ATTACHMENT0: GLenum = 0x8CE0;
const GL_DEPTH_STENCIL_ATTACHMENT: GLenum = 0x821A;
const GL_FRAMEBUFFER_COMPLETE: GLenum = 0x8CD5;
const GL_BGRA: GLenum = 0x80E1;
const GL_UNSIGNED_INT_8_8_8_8_REV: GLenum = 0x8367;
const GL_PACK_ALIGNMENT: GLenum = 0x0D05;
const GL_MAX_SAMPLES: GLenum = 0x8D57;
const GL_COLOR_BUFFER_BIT: u32 = 0x4000;
const GL_NEAREST: GLenum = 0x2600;
const GL_SCISSOR_TEST: GLenum = 0x0C11;
const GL_RASTERIZER_DISCARD: GLenum = 0x8C89;
const GL_PACK_ROW_LENGTH: GLenum = 0x0D02;

/// A winemagic GL context: the CGL context plus, for compatibility-profile requests, the
/// compatibility layer's state (`glcompat`).
pub struct GlContext {
    cgl: CGLContextObj,
    compat: Option<Box<crate::glcompat::Compat>>,
    feedback: Box<crate::glcompat::Feedback>,
    /// Unique for the life of the process (a context's address may be reused).
    id: u64,
    /// `MODE_*` it was created with.
    mode: i32,
    /// Share group: contexts created sharing with another (wglShareLists re-creates them
    /// so, as does win32u's internal context) see each other's renderbuffers and textures.
    group: u64,
    /// The viewport and scissor box were set to the first drawable's size (GL does that at
    /// the first make-current; opengl32 does it only for windows).
    sized: bool,
    /// The framebuffer object standing in for framebuffer 0 of this context's current
    /// drawable (0: none yet).
    drawable_fbo: GLuint,
    /// A multisampled drawable's resolve framebuffer and size (0: not multisampled):
    /// glReadPixels of framebuffer 0 reads the resolved image, as Windows drivers do.
    drawable_resolve: (GLuint, i32, i32),
    /// The current drawable is a zero-blit chain (glpresent.rs): its front buffer is the
    /// surface presented last, which a multisampled read of the front must not resolve into.
    drawable_chain: bool,
}

thread_local! {
    /// The share group of the context current on this thread (0: none).
    static CURRENT_GROUP: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// The context current on this thread (null: none).
    static CURRENT_CTX: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The contexts alive (id -> share group): a drawable's per-context framebuffer objects of a
/// context that is gone went with it and are dropped from its records.
fn live() -> &'static std::sync::Mutex<std::collections::HashMap<u64, u64>> {
    static LIVE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<u64, u64>>> =
        std::sync::OnceLock::new();
    LIVE.get_or_init(Default::default)
}

/// Contexts current on some thread (a context is current on one thread at most), with the
/// drawable each one's framebuffer 0 stands for (its `FbCell` address, 0: none yet): a
/// zero-blit present copies instead while another context is current on the same drawable
/// elsewhere (it may be drawing into the back surface the present would hand over).
fn current_anywhere() -> &'static std::sync::Mutex<std::collections::HashMap<u64, usize>> {
    static CUR: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<u64, usize>>> =
        std::sync::OnceLock::new();
    CUR.get_or_init(Default::default)
}

/// `VMMATE_GL_TRACE=1`: drawable framebuffer events on stderr (the engine log).
fn trace_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_GL_TRACE").is_ok_and(|v| v == "1"))
}

/// GL names of a share group to delete when one of its contexts is next current (objects of
/// drawables freed, resized or pruned while another group was current): textures and
/// renderbuffers only (framebuffer objects are per context and go with it).
#[derive(Default)]
struct Pending {
    textures: Vec<GLuint>,
    renderbuffers: Vec<GLuint>,
}

fn pending() -> &'static std::sync::Mutex<std::collections::HashMap<u64, Pending>> {
    static P: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<u64, Pending>>> =
        std::sync::OnceLock::new();
    P.get_or_init(Default::default)
}

/// Delete `textures` and `renderbuffers` of share group `group`: now when a context of it is
/// current on this thread, else at its next make-current.
fn delete_in_group(group: u64, textures: &[GLuint], renderbuffers: &[GLuint]) {
    let (textures, renderbuffers): (Vec<GLuint>, Vec<GLuint>) = (
        textures.iter().copied().filter(|&n| n != 0).collect(),
        renderbuffers.iter().copied().filter(|&n| n != 0).collect(),
    );
    if group == 0 || (textures.is_empty() && renderbuffers.is_empty()) {
        return;
    }
    if CURRENT_GROUP.with(|g| g.get()) == group {
        // SAFETY: a context of the names' share group is current.
        unsafe {
            glDeleteTextures(textures.len() as i32, textures.as_ptr());
            glDeleteRenderbuffers(renderbuffers.len() as i32, renderbuffers.as_ptr());
        }
        return;
    }
    // under the live lock, and only while a context of the group lives: a group whose last
    // context is gone took its names with it (and destroy dropped its queue)
    let Ok(l) = live().lock() else { return };
    if l.values().any(|&g| g == group)
        && let Ok(mut p) = pending().lock()
    {
        let e = p.entry(group).or_default();
        e.textures.extend(textures);
        e.renderbuffers.extend(renderbuffers);
    }
}

/// Framebuffer objects of a context (they are per context, not shared) to delete when it is
/// next current: another context's objects of a drawable freed or resized, which would
/// otherwise keep the drawable's textures (and their IOSurfaces) alive while it lives.
fn ctx_pending() -> &'static std::sync::Mutex<std::collections::HashMap<u64, Vec<GLuint>>> {
    static P: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<u64, Vec<GLuint>>>> =
        std::sync::OnceLock::new();
    P.get_or_init(Default::default)
}

/// Delete framebuffer objects `fbos` of context `ctx`: now when it is current on this thread,
/// else at its next make-current (nothing when it is gone: they went with it).
fn delete_fbos_in(ctx: u64, fbos: &[GLuint]) {
    let fbos: Vec<GLuint> = fbos.iter().copied().filter(|&n| n != 0).collect();
    if ctx == 0 || fbos.is_empty() {
        return;
    }
    if current().is_some_and(|c| c.id == ctx) {
        // SAFETY: the names' context is current on this thread.
        unsafe { glDeleteFramebuffers(fbos.len() as i32, fbos.as_ptr()) };
        if let Some(c) = current()
            && fbos.contains(&c.drawable_fbo)
        {
            c.drawable_fbo = 0;
            c.drawable_resolve = (0, 0, 0);
        }
        return;
    }
    // under the live lock, so a context destroyed meanwhile cannot leave an entry behind
    let Ok(l) = live().lock() else { return };
    if l.contains_key(&ctx)
        && let Ok(mut p) = ctx_pending().lock()
    {
        p.entry(ctx).or_default().extend(fbos);
    }
}

/// At make-current: delete what is pending for the group (see [`delete_in_group`]).
fn drain_pending(group: u64) {
    let Some(p) = pending().lock().ok().and_then(|mut p| p.remove(&group)) else {
        return;
    };
    // SAFETY: a context of the group was just made current on this thread.
    unsafe {
        glDeleteTextures(p.textures.len() as i32, p.textures.as_ptr());
        glDeleteRenderbuffers(p.renderbuffers.len() as i32, p.renderbuffers.as_ptr());
    }
}

/// The context current on this thread.
fn current() -> Option<&'static mut GlContext> {
    let p = CURRENT_CTX.with(|c| c.get()) as *mut GlContext;
    // SAFETY: CURRENT_CTX holds a live context made current on this thread (cleared when it
    // is destroyed); only this thread uses it while it is current here.
    unsafe { p.as_mut() }
}

/// The framebuffer standing in for framebuffer 0 of the current context's drawable (what
/// win32u's own glDrawPixels / glCopyPixels at make-current mean, before opengl32 binds it).
fn drawable_fbo() -> GLuint {
    current().map_or(0, |c| c.drawable_fbo)
}

/// The share group and id of `ctx` ((0, 0) for null).
///
/// # Safety
/// `ctx` is null or a live context from `vmm_gl_context_create`.
unsafe fn ids_of(ctx: *mut c_void) -> (u64, u64) {
    // SAFETY: per the contract.
    unsafe { ctx.cast::<GlContext>().as_ref() }.map_or((0, 0), |c| (c.group, c.id))
}

/// `vmm_gl_context_create` modes.
pub const MODE_LEGACY: i32 = 0;
pub const MODE_CORE: i32 = 1;
pub const MODE_COMPAT: i32 = 2;

/// The mode for legacy (pre-3.0) context requests. Windows answers them with its newest
/// compatibility context; winemagic gives them 4.1 core behind the compatibility layer
/// (fixed function included), so GL 3+ functions and their extension queries work as on
/// Windows (Wine's opengl32 reports GL_NUM_EXTENSIONS for any context but withholds
/// glGetStringi from Apple's 2.1 one). `VMMATE_GL_LEGACY=apple` (an
/// engine's `vmmate-engine.json` env) restores Apple's 2.1 legacy context.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_gl_legacy_mode() -> i32 {
    static MODE: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("VMMATE_GL_LEGACY").as_deref() {
        Ok("apple") => MODE_LEGACY,
        _ => MODE_COMPAT,
    })
}

/// A windowless context: legacy 2.1 (`MODE_LEGACY`), core 4.1 (`MODE_CORE`; the highest
/// macOS offers, and Windows drivers return any compatible version >= the requested one),
/// or core 4.1 behind the compatibility layer (`MODE_COMPAT`). Null on failure.
///
/// # Safety
/// `share` is null or a live context from this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_gl_context_create(mode: i32, share: *mut c_void) -> *mut c_void {
    let attrs = [
        PFA_ACCELERATED,
        PFA_COLOR_SIZE,
        24,
        PFA_ALPHA_SIZE,
        8,
        PFA_DEPTH_SIZE,
        24,
        PFA_STENCIL_SIZE,
        8,
        PFA_PROFILE,
        if mode == MODE_LEGACY {
            PROFILE_LEGACY
        } else {
            PROFILE_GL4_CORE
        },
        0,
    ];
    // SAFETY: per the contract, share is null or one of ours.
    let share_ctx = unsafe { share.cast::<GlContext>().as_ref() };
    let share_cgl = share_ctx.map_or(std::ptr::null_mut(), |c| c.cgl);
    let (mut pix, mut n, mut cgl) = (std::ptr::null_mut(), 0, std::ptr::null_mut());
    // SAFETY: attrs is 0-terminated; out-pointers are valid.
    unsafe {
        if CGLChoosePixelFormat(attrs.as_ptr(), &mut pix, &mut n) != 0 || pix.is_null() {
            return std::ptr::null_mut();
        }
        let rc = CGLCreateContext(pix, share_cgl, &mut cgl);
        CGLDestroyPixelFormat(pix);
        if rc != 0 {
            return std::ptr::null_mut();
        }
    }
    let compat = (mode == MODE_COMPAT).then(crate::glcompat::Compat::new);
    let feedback = crate::glcompat::Feedback::new();
    crate::glcompat::stats_register();
    static IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = IDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // a new group is named after its first context
    let group = share_ctx.map_or(id, |c| c.group);
    if let Ok(mut l) = live().lock() {
        l.insert(id, group);
    }
    Box::into_raw(Box::new(GlContext {
        cgl,
        compat,
        feedback,
        id,
        mode,
        group,
        sized: false,
        drawable_fbo: 0,
        drawable_resolve: (0, 0, 0),
        drawable_chain: false,
    }))
    .cast()
}

/// # Safety
/// `ctx` comes from `vmm_gl_context_create` and is not current on another thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_gl_context_destroy(ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: per the contract; the box came from vmm_gl_context_create.
    let mut c = unsafe { Box::from_raw(ctx.cast::<GlContext>()) };
    if let Some(compat) = c.compat.as_deref_mut() {
        crate::glcompat::forget(compat);
    }
    crate::glcompat::Feedback::forget(c.feedback.as_mut());
    if let Ok(mut cur) = current_anywhere().lock() {
        cur.remove(&c.id);
    }
    if let Ok(mut l) = live().lock() {
        l.remove(&c.id);
        if let Ok(mut p) = ctx_pending().lock() {
            p.remove(&c.id);
        }
        // the group's last context: what is pending for the group goes with it
        if !l.values().any(|&g| g == c.group)
            && let Ok(mut p) = pending().lock()
        {
            p.remove(&c.group);
        }
    }
    // destroyed while current on this thread: CGL makes it non-current
    CURRENT_CTX.with(|g| {
        if g.get() == ctx as usize {
            g.set(0);
            CURRENT_GROUP.with(|g| g.set(0));
        }
    });
    // SAFETY: per the contract. Its GL objects go with it.
    unsafe { CGLDestroyContext(c.cgl) };
}

/// Make `ctx` current on this thread (null: none). False on failure.
///
/// # Safety
/// `ctx` is null or a live context from `vmm_gl_context_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_gl_make_current(ctx: *mut c_void) -> i32 {
    // SAFETY: per the contract.
    let mut c = unsafe { ctx.cast::<GlContext>().as_mut() };
    let cgl = c.as_ref().map_or(std::ptr::null_mut(), |c| c.cgl);
    let group = c.as_ref().map_or(0, |c| c.group);
    // Leaving a context: flush it, so what it drew into objects its share group sees (a
    // drawable's renderbuffers, pbuffers, textures) is there for the next context (Apple's
    // rule for shared objects across contexts; Windows drivers behave as if flushed).
    let prev = CURRENT_CTX.with(|g| g.get());
    if prev != 0 && prev != ctx as usize {
        unsafe extern "C" {
            fn glFlush();
        }
        // SAFETY: the previous context is still current on this thread.
        unsafe { glFlush() };
    }
    // SAFETY: CGL validates the handle; null clears the current context.
    if unsafe { CGLSetCurrentContext(cgl) } != 0 {
        return 0;
    }
    let compat = c
        .as_mut()
        .and_then(|c| c.compat.as_deref_mut())
        .map_or(std::ptr::null_mut(), |p| p as *mut _);
    // SAFETY: compat belongs to the context just made current on this thread.
    unsafe { crate::glcompat::set_current(compat) };
    let feedback = c
        .as_mut()
        .map_or(std::ptr::null_mut(), |c| c.feedback.as_mut() as *mut _);
    // SAFETY: feedback is null or belongs to the context just made current on this thread.
    unsafe { crate::glcompat::Feedback::set_current(feedback) };
    if prev != ctx as usize
        && let Ok(mut cur) = current_anywhere().lock()
    {
        // SAFETY: `prev` was made current on this thread and is live (destroy clears it).
        if let Some(p) = unsafe { (prev as *const GlContext).as_ref() } {
            cur.remove(&p.id);
        }
        if let Some(c) = &c {
            cur.insert(c.id, 0);
        }
    }
    CURRENT_GROUP.with(|g| g.set(group));
    CURRENT_CTX.with(|g| g.set(ctx as usize));
    if group != 0 {
        drain_pending(group);
    }
    if let Some(c) = c {
        let fbos = ctx_pending().lock().ok().and_then(|mut p| p.remove(&c.id));
        if let Some(fbos) = fbos {
            // SAFETY: the names' context was just made current on this thread.
            unsafe { glDeleteFramebuffers(fbos.len() as i32, fbos.as_ptr()) };
            if fbos.contains(&c.drawable_fbo) {
                c.drawable_fbo = 0;
                c.drawable_resolve = (0, 0, 0);
            }
        }
    }
    1
}

#[link(name = "IOSurface", kind = "framework")]
unsafe extern "C" {
    static kIOSurfaceWidth: *const c_void;
    static kIOSurfaceHeight: *const c_void;
    static kIOSurfaceBytesPerElement: *const c_void;
    static kIOSurfacePixelFormat: *const c_void;
    fn IOSurfaceCreate(props: *const c_void) -> *mut c_void;
    fn IOSurfaceGetWidth(s: *mut c_void) -> usize;
    fn IOSurfaceGetHeight(s: *mut c_void) -> usize;
    fn IOSurfaceGetBytesPerElement(s: *mut c_void) -> usize;
    fn IOSurfaceGetBytesPerRow(s: *mut c_void) -> usize;
    fn IOSurfaceGetAllocSize(s: *mut c_void) -> usize;
}

/// Whether a `w` x `h` BGRA texture fits a single-plane surface of `sw` x `sh` elements of
/// `bpe` bytes, `row` bytes per row, `alloc` bytes: what OpenGL is asked to bind over it must
/// stay inside its memory (checked arithmetic; empty sizes do not fit).
fn bgra_fits(
    (w, h): (i32, i32),
    (sw, sh): (usize, usize),
    bpe: usize,
    row: usize,
    alloc: usize,
) -> bool {
    let (Ok(w), Ok(h)) = (usize::try_from(w), usize::try_from(h)) else {
        return false;
    };
    w > 0
        && h > 0
        && w <= sw
        && h <= sh
        && bpe == 4
        && w.checked_mul(4).is_some_and(|u| u <= row)
        && row.checked_mul(h).is_some_and(|e| e <= alloc)
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFNumberCreate(alloc: *const c_void, ty: isize, value: *const c_void) -> *const c_void;
    fn CFDictionaryCreate(
        alloc: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        n: isize,
        key_cb: *const c_void,
        value_cb: *const c_void,
    ) -> *const c_void;
    fn CFRelease(cf: *const c_void);
}

unsafe extern "C" {
    fn CGLGetCurrentContext() -> CGLContextObj;
    fn CGLTexImageIOSurface2D(
        ctx: CGLContextObj,
        target: GLenum,
        internal: GLenum,
        w: i32,
        h: i32,
        format: GLenum,
        ty: GLenum,
        surface: *mut c_void,
        plane: u32,
    ) -> i32;
}

const GL_TEXTURE_RECTANGLE: GLenum = 0x84F5;
/// The largest drawable side (Apple's rectangle-texture and renderbuffer limit).
const MAX_DRAWABLE_SIZE: i32 = 16384;
const GL_TEXTURE_BINDING_RECTANGLE: GLenum = 0x84F6;

/// A drawable's colour buffer: a BGRA IOSurface, memory outside any GL context or share
/// group, bound as a rectangle texture in every context the drawable is current in. So
/// every context sees what any other drew, shared or not (a Windows window's buffers belong
/// to the window, not to a context; Wine's opengl32 test_window_dc).
struct ColourSurface(*mut c_void);

#[cfg(all(feature = "gpu", target_os = "macos"))]
impl ColourSurface {
    /// The surface's IOSurfaceID (looked up again by the deferred flush presents).
    fn id(&self) -> u32 {
        #[link(name = "IOSurface", kind = "framework")]
        unsafe extern "C" {
            fn IOSurfaceGetID(s: *mut c_void) -> u32;
        }
        // SAFETY: a live IOSurfaceRef we hold a reference to.
        unsafe { IOSurfaceGetID(self.0) }
    }
}

// SAFETY: IOSurfaceRef is a thread-safe CoreFoundation object; only retained/released here.
unsafe impl Send for ColourSurface {}

impl ColourSurface {
    fn new(w: i32, h: i32) -> Option<ColourSurface> {
        const CF_SINT32: isize = 3;
        // the largest rectangle texture it is bound as (a guest-sized window must not make
        // GB-sized surfaces GL then refuses)
        if !(1..=MAX_DRAWABLE_SIZE).contains(&w) || !(1..=MAX_DRAWABLE_SIZE).contains(&h) {
            return None;
        }
        let vals: [i32; 4] = [w, h, 4, i32::from_be_bytes(*b"BGRA")];
        // SAFETY: CF objects made here are released here; the keys are the framework's.
        unsafe {
            let keys = [
                kIOSurfaceWidth,
                kIOSurfaceHeight,
                kIOSurfaceBytesPerElement,
                kIOSurfacePixelFormat,
            ];
            let nums = vals
                .map(|v| CFNumberCreate(std::ptr::null(), CF_SINT32, (&v as *const i32).cast()));
            if nums.iter().any(|n| n.is_null()) {
                nums.iter()
                    .filter(|n| !n.is_null())
                    .for_each(|n| CFRelease(*n));
                return None;
            }
            let dict = CFDictionaryCreate(
                std::ptr::null(),
                keys.as_ptr(),
                nums.as_ptr(),
                4,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            nums.iter().for_each(|n| CFRelease(*n));
            if dict.is_null() {
                return None;
            }
            let s = IOSurfaceCreate(dict);
            CFRelease(dict);
            (!s.is_null()).then_some(ColourSurface(s))
        }
    }

    /// Bind the surface to rectangle texture `tex` of the current context. False on failure.
    ///
    /// # Safety
    /// A context is current; `tex` is a texture name of it.
    unsafe fn bind(&self, tex: GLuint, w: i32, h: i32) -> bool {
        const GL_RGBA: GLenum = 0x1908;
        // SAFETY: a live surface (ours).
        let fits = unsafe {
            bgra_fits(
                (w, h),
                (IOSurfaceGetWidth(self.0), IOSurfaceGetHeight(self.0)),
                IOSurfaceGetBytesPerElement(self.0),
                IOSurfaceGetBytesPerRow(self.0),
                IOSurfaceGetAllocSize(self.0),
            )
        };
        if !fits {
            return false;
        }
        // SAFETY: per the contract; the previous binding is restored; GL retains the
        // surface for as long as the texture uses it.
        unsafe {
            let mut prev = 0;
            glGetIntegerv(GL_TEXTURE_BINDING_RECTANGLE, &mut prev);
            glBindTexture(GL_TEXTURE_RECTANGLE, tex);
            let rc = CGLTexImageIOSurface2D(
                CGLGetCurrentContext(),
                GL_TEXTURE_RECTANGLE,
                GL_RGBA,
                w,
                h,
                GL_BGRA,
                GL_UNSIGNED_INT_8_8_8_8_REV,
                self.0,
                0,
            );
            glBindTexture(GL_TEXTURE_RECTANGLE, prev as GLuint);
            rc == 0
        }
    }
}

impl Drop for ColourSurface {
    fn drop(&mut self) {
        // SAFETY: we own one reference (textures still bound to it hold their own).
        unsafe { CFRelease(self.0) };
    }
}

/// A drawable's objects in one context: its framebuffer object, the colour textures over
/// the drawable's IOSurfaces and its depth + stencil renderbuffer (per context: framebuffer
/// objects are not shared, and contexts of other share groups cannot see each other's
/// textures), and the storage generation they are bound to.
struct CtxFbo {
    ctx: u64,
    group: u64,
    fbo: GLuint,
    /// One per surface of the drawable (3 for a zero-blit chain).
    tex: [GLuint; 3],
    depth: GLuint,
    /// A multisampled drawable (`Framebuffer::samples` > 1): `fbo` renders into these
    /// multisample colour renderbuffers (front, back), resolved into the textures through
    /// `resolve` (a framebuffer object over them) before every present.
    ms: [GLuint; 2],
    resolve: GLuint,
    generation: u64,
    /// The chain rotation the colour attachments point at (`Framebuffer::rot`).
    rot: usize,
}

/// The off-screen default framebuffer of one drawable (a window, pbuffer or memory DC):
/// colour buffers in IOSurfaces (front, back when double-buffered) that every context sees,
/// and per context it has been current in a framebuffer object over them with a depth +
/// stencil buffer of its own (made once, reused when the context comes back).
pub struct Framebuffer {
    surfaces: Vec<ColourSurface>,
    width: i32,
    height: i32,
    double: bool,
    /// Samples per pixel of a multisampled pixel format (0: none; WGL_ARB_multisample).
    samples: i32,
    /// Bumped whenever the surfaces are re-made (resize): another context's objects of an
    /// older generation are re-bound when that context comes back.
    generation: u64,
    fbos: Vec<CtxFbo>,
    /// Present readback (the fallback), bottom-up BGRA rows; reused every frame (no
    /// allocation per present: a 1024x600 window is 2.4 MB, 60 times a second).
    pixels: Vec<u8>,
    /// Swap-interval pacing: its own lock, so a present sleeps without holding the
    /// framebuffer's (another thread's make-current of the drawable does not wait for it).
    pacer: std::sync::Arc<std::sync::Mutex<crate::pace::Pacer>>,
    /// Zero-copy present surfaces, per context (their framebuffers are per context too).
    #[cfg(all(feature = "gpu", target_os = "macos"))]
    zero_copy: Vec<(u64, u64, crate::glpresent::ZeroCopy)>,
    /// A zero-blit chain (`VMMATE_GL_ZEROBLIT=1`, double-buffered, on a window layer): 3
    /// colour surfaces; attachment `a` (0 front, 1 back) is surface `(a + rot) % 3`, and each
    /// present posts the back surface to the layer's feed and moves `rot` on (glpresent.rs).
    chain: bool,
    rot: usize,
    #[cfg(all(feature = "gpu", target_os = "macos"))]
    zero_blit: crate::glpresent::ZeroBlit,
}

impl Framebuffer {
    /// Create for the current context. Attachment 0 = front, 1 = back. Like a Windows
    /// window's default framebuffer, a double-buffered one draws to and reads from the
    /// back buffer until the app says otherwise.
    fn create(width: i32, height: i32, double: bool, samples: i32) -> Option<Self> {
        let mut fb = Framebuffer {
            surfaces: Vec::new(),
            width,
            height,
            double,
            samples,
            generation: 0,
            fbos: Vec::new(),
            pixels: Vec::new(),
            pacer: Default::default(),
            #[cfg(all(feature = "gpu", target_os = "macos"))]
            zero_copy: Vec::new(),
            chain: false,
            rot: 0,
            #[cfg(all(feature = "gpu", target_os = "macos"))]
            zero_blit: Default::default(),
        };
        if !fb.allocate(width, height, double, samples) {
            return None;
        }
        let id = current().map_or(0, |c| c.id);
        (fb.fbo_in(id) != 0).then_some(fb)
    }

    /// (Re)make the colour surfaces at `width` x `height`, single or double. False when
    /// IOSurface creation fails: nothing changes then (size, surfaces and generation stay
    /// consistent with each other).
    fn allocate(&mut self, width: i32, height: i32, double: bool, samples: i32) -> bool {
        let n = match (double, self.chain) {
            (true, true) => 3,
            (true, false) => 2,
            (false, _) => 1,
        };
        let Some(s) = (0..n)
            .map(|_| ColourSurface::new(width, height))
            .collect::<Option<Vec<_>>>()
        else {
            return false;
        };
        (self.width, self.height, self.double, self.samples) = (width, height, double, samples);
        self.chain &= double;
        self.surfaces = s;
        self.generation += 1;
        self.rot = 0;
        #[cfg(all(feature = "gpu", target_os = "macos"))]
        self.zero_blit.reset();
        true
    }

    /// Turns a double-buffered drawable's colour buffers into a zero-blit chain: a third
    /// surface (the two there keep their images). False when it cannot be made.
    #[cfg(all(feature = "gpu", target_os = "macos"))]
    fn grow_chain(&mut self) -> bool {
        if self.chain {
            return true;
        }
        if !self.double || self.surfaces.len() != 2 {
            return false;
        }
        let Some(s) = ColourSurface::new(self.width, self.height) else {
            return false;
        };
        // Same generation: each context binds the new surface when it next needs its
        // framebuffer (`fbo_in`), and nothing else is re-made (a multisampled drawable's
        // samples survive). Rotation 0 points the attachments where they were.
        self.surfaces.push(s);
        self.chain = true;
        self.rot = 0;
        true
    }

    /// The surface behind colour attachment `attach` (0 front, 1 back).
    fn surface_of(&self, attach: usize) -> usize {
        if self.chain {
            (attach + self.rot) % self.surfaces.len()
        } else {
            attach
        }
    }

    /// Binds the chain's third surface to a new texture name of entry `e` (its context's);
    /// `e.tex[2]` stays 0 when it cannot be bound.
    ///
    /// # Safety
    /// `e`'s context is current.
    unsafe fn bind_third(&self, e: &mut CtxFbo) {
        // SAFETY: per the contract: a texture name of the current context.
        unsafe {
            glGenTextures(1, &mut e.tex[2]);
            if !self.surfaces[2].bind(e.tex[2], self.width, self.height) {
                glDeleteTextures(1, &e.tex[2]);
                e.tex[2] = 0;
            }
        }
    }

    /// The wait for the feed's last use of the surface the next zero-blit present makes the
    /// back buffer (nothing to wait for before the chain exists).
    #[cfg(all(feature = "gpu", target_os = "macos"))]
    fn next_back_idle(&self) -> crate::glpresent::IdleWait {
        if !self.chain {
            return crate::glpresent::IdleWait::none();
        }
        self.zero_blit.idle((2 + self.rot) % self.surfaces.len())
    }

    /// Whether context `ctx`'s objects cover every surface of the chain.
    #[cfg(all(feature = "gpu", target_os = "macos"))]
    fn chain_bound(&self, ctx: u64) -> bool {
        self.fbos
            .iter()
            .any(|e| e.ctx == ctx && e.tex.iter().take(self.surfaces.len()).all(|&t| t != 0))
    }

    /// Points entry `e`'s colour attachments at the chain's current rotation (its other
    /// objects stay as they are).
    ///
    /// # Safety
    /// `e`'s context is current and `e` is bound to the current generation.
    unsafe fn reattach(&self, e: &mut CtxFbo) {
        // the framebuffer object over the colour textures: the drawable's own, or the resolve
        // target of a multisampled one
        let fbo = if e.resolve != 0 { e.resolve } else { e.fbo };
        // SAFETY: per the contract: names of the current context; bindings restored.
        unsafe {
            let (mut prev_draw, mut prev_read) = (0, 0);
            glGetIntegerv(GL_FRAMEBUFFER_BINDING, &mut prev_draw);
            glGetIntegerv(GL_READ_FRAMEBUFFER_BINDING, &mut prev_read);
            glBindFramebuffer(GL_DRAW_FRAMEBUFFER, fbo);
            for i in 0..2 {
                let tex = if i < self.surfaces.len() {
                    e.tex[self.surface_of(i)]
                } else {
                    0
                };
                glFramebufferTexture2D(
                    GL_DRAW_FRAMEBUFFER,
                    GL_COLOR_ATTACHMENT0 + i as GLenum,
                    GL_TEXTURE_RECTANGLE,
                    tex,
                    0,
                );
            }
            glBindFramebuffer(GL_DRAW_FRAMEBUFFER, prev_draw as GLuint);
            glBindFramebuffer(GL_READ_FRAMEBUFFER, prev_read as GLuint);
        }
        e.rot = self.rot;
    }

    /// Bind entry `e`'s objects to the current surfaces and size, and complete its framebuffer
    /// object. False when it cannot be completed.
    ///
    /// # Safety
    /// `e`'s context is current.
    unsafe fn bind_entry(&self, e: &mut CtxFbo) -> bool {
        // SAFETY: per the contract: names of the current context; bindings restored.
        unsafe {
            for (i, s) in self.surfaces.iter().enumerate() {
                // A texture name is bound to one surface for its whole life: a resized
                // drawable's surfaces get new names, the old ones are deleted. Apple's
                // OpenGL re-specifying a name that work not yet waited for still used at the
                // old size made its Metal texture with the old width over the new surface's
                // rows (1920 wide over 2560-byte rows: memory past the surface; Metal's
                // validation aborted ddraw's tests, 2026-10-19; test
                // shrinking_drawable_with_work_in_flight).
                // (the new name is made before the old one goes, so it is never the same)
                if e.tex[i] != 0 && e.generation != self.generation {
                    let old = e.tex[i];
                    glGenTextures(1, &mut e.tex[i]);
                    glDeleteTextures(1, &old);
                }
                if e.tex[i] == 0 {
                    glGenTextures(1, &mut e.tex[i]);
                }
                if !s.bind(e.tex[i], self.width, self.height) {
                    return false;
                }
            }
            // a back buffer that went (double to single): its texture holds the old surface
            for t in e.tex.iter_mut().skip(self.surfaces.len()) {
                if *t != 0 {
                    glDeleteTextures(1, t);
                    *t = 0;
                }
            }
            let mut prev_rb = 0;
            glGetIntegerv(GL_RENDERBUFFER_BINDING, &mut prev_rb);
            // multisampled: as many samples as the GPU's GL offers, at most what was asked
            let samples = if self.samples > 1 {
                let mut max = 0;
                glGetIntegerv(GL_MAX_SAMPLES, &mut max);
                self.samples.min(max)
            } else {
                0
            };
            let storage = |fmt: GLenum| {
                if samples > 1 {
                    glRenderbufferStorageMultisample(
                        GL_RENDERBUFFER,
                        samples,
                        fmt,
                        self.width,
                        self.height,
                    );
                } else {
                    glRenderbufferStorage(GL_RENDERBUFFER, fmt, self.width, self.height);
                }
            };
            if e.depth == 0 {
                glGenRenderbuffers(1, &mut e.depth);
            }
            glBindRenderbuffer(GL_RENDERBUFFER, e.depth);
            storage(GL_DEPTH24_STENCIL8);
            for i in 0..2 {
                let wanted = samples > 1 && i < self.surfaces.len();
                if wanted {
                    if e.ms[i] == 0 {
                        glGenRenderbuffers(1, &mut e.ms[i]);
                    }
                    glBindRenderbuffer(GL_RENDERBUFFER, e.ms[i]);
                    storage(GL_RGBA8);
                } else if e.ms[i] != 0 {
                    glDeleteRenderbuffers(1, &e.ms[i]);
                    e.ms[i] = 0;
                }
            }
            glBindRenderbuffer(GL_RENDERBUFFER, prev_rb as GLuint);
            // draw and read bindings saved and restored separately (an app may read from
            // another framebuffer than it draws to)
            let (mut prev_draw, mut prev_read) = (0, 0);
            glGetIntegerv(GL_FRAMEBUFFER_BINDING, &mut prev_draw);
            glGetIntegerv(GL_READ_FRAMEBUFFER_BINDING, &mut prev_read);
            // the colour textures: the app's framebuffer object's attachments, or the resolve
            // target's when multisampled
            let mut resolved = true;
            if samples > 1 {
                if e.resolve == 0 {
                    glGenFramebuffers(1, &mut e.resolve);
                }
                glBindFramebuffer(GL_FRAMEBUFFER, e.resolve);
                for i in 0..2 {
                    let tex = if i < self.surfaces.len() {
                        e.tex[self.surface_of(i)]
                    } else {
                        0
                    };
                    glFramebufferTexture2D(
                        GL_FRAMEBUFFER,
                        GL_COLOR_ATTACHMENT0 + i as GLenum,
                        GL_TEXTURE_RECTANGLE,
                        tex,
                        0,
                    );
                }
                resolved = glCheckFramebufferStatus(GL_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE;
            } else if e.resolve != 0 {
                glDeleteFramebuffers(1, &e.resolve);
                e.resolve = 0;
            }
            if e.fbo == 0 {
                glGenFramebuffers(1, &mut e.fbo);
            }
            glBindFramebuffer(GL_FRAMEBUFFER, e.fbo);
            for i in 0..2 {
                let attach = GL_COLOR_ATTACHMENT0 + i as GLenum;
                if samples > 1 {
                    glFramebufferRenderbuffer(GL_FRAMEBUFFER, attach, GL_RENDERBUFFER, e.ms[i]);
                } else {
                    let tex = if i < self.surfaces.len() {
                        e.tex[self.surface_of(i)]
                    } else {
                        0
                    };
                    glFramebufferTexture2D(GL_FRAMEBUFFER, attach, GL_TEXTURE_RECTANGLE, tex, 0);
                }
            }
            glFramebufferRenderbuffer(
                GL_FRAMEBUFFER,
                GL_DEPTH_STENCIL_ATTACHMENT,
                GL_RENDERBUFFER,
                e.depth,
            );
            let current = GL_COLOR_ATTACHMENT0 + self.current_index();
            glDrawBuffer(current);
            glReadBuffer(current);
            let ok =
                resolved && glCheckFramebufferStatus(GL_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE;
            glBindFramebuffer(GL_DRAW_FRAMEBUFFER, prev_draw as GLuint);
            glBindFramebuffer(GL_READ_FRAMEBUFFER, prev_read as GLuint);
            if ok {
                e.generation = self.generation;
                e.rot = self.rot;
            }
            ok
        }
    }

    /// This drawable's framebuffer object in context `ctx` (the current one): made the
    /// first time, re-bound after a resize. 0 when it cannot be completed.
    fn fbo_in(&mut self, ctx: u64) -> GLuint {
        if ctx == 0 {
            return 0;
        }
        if let Some(i) = self.fbos.iter().position(|f| f.ctx == ctx) {
            let mut e = self.fbos.swap_remove(i);
            let ok = if e.generation != self.generation {
                // SAFETY: e's context is the current one.
                unsafe { self.bind_entry(&mut e) }
            } else {
                // A chain's third surface (`grow_chain`), bound here in this context. If it
                // cannot be, the chain stays at rotation 0 in this context (zero-blit presents
                // check for it), which points the attachments where they always were.
                if self.surfaces.len() == 3 && e.tex[2] == 0 {
                    // SAFETY: as above; e is bound to this generation.
                    unsafe { self.bind_third(&mut e) };
                }
                if e.rot != self.rot && (self.surfaces.len() < 3 || e.tex[2] != 0) {
                    // SAFETY: as above.
                    unsafe { self.reattach(&mut e) };
                }
                true
            };
            let fbo = if ok { e.fbo } else { 0 };
            self.fbos.push(e);
            return fbo;
        }
        let group = CURRENT_GROUP.with(|g| g.get());
        let mut e = CtxFbo {
            ctx,
            group,
            fbo: 0,
            tex: [0; 3],
            depth: 0,
            ms: [0; 2],
            resolve: 0,
            generation: 0,
            rot: 0,
        };
        // SAFETY: the context is current.
        if !unsafe { self.bind_entry(&mut e) } {
            // SAFETY: our names, in the current context.
            unsafe { delete_entry(&e, true) };
            return 0;
        }
        let fbo = e.fbo;
        self.fbos.push(e);
        fbo
    }

    /// Forget the objects of contexts that are gone (their framebuffers went with them);
    /// their textures and renderbuffers, objects of their share group, are deleted when a
    /// context of that group is current (else they go with the group).
    fn prune(&mut self) {
        // the live set copied out: delete_in_group takes the live lock itself
        let Ok(alive) = live()
            .lock()
            .map(|l| l.keys().copied().collect::<Vec<u64>>())
        else {
            return;
        };
        self.fbos.retain(|f| {
            let keep = alive.contains(&f.ctx);
            if !keep {
                // its framebuffer object went with the context; its textures and
                // renderbuffer are the group's
                delete_in_group(f.group, &f.tex, &[f.depth, f.ms[0], f.ms[1]]);
            }
            keep
        });
        #[cfg(all(feature = "gpu", target_os = "macos"))]
        self.zero_copy.retain_mut(|(c, g, z)| {
            let keep = alive.contains(c);
            if !keep {
                // its framebuffers went with the context
                delete_in_group(*g, &z.take().0, &[]);
            }
            keep
        });
    }

    /// The zero-blit chain's rotation (None: no chain).
    #[cfg(all(test, feature = "gpu", target_os = "macos"))]
    pub(crate) fn chain_rot(&self) -> Option<usize> {
        self.chain.then_some(self.rot)
    }

    /// Bytes of the readback buffer (0 while presents are zero-copy).
    #[cfg(all(test, feature = "gpu", target_os = "macos"))]
    pub(crate) fn readback_len(&self) -> usize {
        self.pixels.len()
    }

    /// The framebuffer object whose colour attachment `index` holds the image to present
    /// in context `ctx` (the current one): the drawable's own, or for a multisampled one its
    /// resolve target, resolved into now. 0 when there is none.
    #[cfg(all(feature = "gpu", target_os = "macos"))]
    fn present_fbo(&mut self, ctx: u64, index: u32) -> GLuint {
        self.present_fbo_with(ctx, index, true)
    }

    /// [`Self::present_fbo`]; `resolve` false: the resolve target as it is (resolved just
    /// before by the caller).
    fn present_fbo_with(&mut self, ctx: u64, index: u32, resolve: bool) -> GLuint {
        let fbo = self.fbo_in(ctx);
        if fbo == 0 || self.samples <= 1 {
            return fbo;
        }
        let Some(e) = self.fbos.iter().find(|f| f.ctx == ctx) else {
            return 0;
        };
        if resolve {
            // SAFETY: ctx is current (fbo_in made or found its objects there).
            unsafe { resolve_samples(e.fbo, e.resolve, index, self.width, self.height) };
        }
        e.resolve
    }

    /// The attachment rendering goes to by default: back (1) or the only buffer (0).
    fn current_index(&self) -> u32 {
        u32::from(self.double)
    }

    /// Delete what the current context may delete: its own framebuffer object and the
    /// textures and renderbuffers of every context of its share group (objects of the group);
    /// the rest goes with its contexts. The IOSurfaces go when no texture holds them.
    fn delete(&mut self) {
        let cur = current().map_or(0, |c| c.id);
        #[cfg(all(feature = "gpu", target_os = "macos"))]
        self.zero_blit.reset();
        #[cfg(all(feature = "gpu", target_os = "macos"))]
        for (c, g, z) in self.zero_copy.iter_mut() {
            if *c == cur {
                z.delete();
            } else {
                let (tex, fbos) = z.take();
                delete_fbos_in(*c, &fbos);
                delete_in_group(*g, &tex, &[]);
            }
        }
        for f in self.fbos.iter() {
            if f.ctx == cur {
                // SAFETY: this context's own objects, current.
                unsafe { delete_entry(f, true) };
                if let Some(c) = current()
                    && c.drawable_fbo == f.fbo
                {
                    // the name may be handed out again: it is no longer the drawable's
                    c.drawable_fbo = 0;
                    c.drawable_resolve = (0, 0, 0);
                }
            } else {
                // another context's framebuffer object is deleted when it is next current
                // (until then it would keep the textures alive); textures and renderbuffer
                // are its group's
                delete_fbos_in(f.ctx, &[f.fbo, f.resolve]);
                delete_in_group(f.group, &f.tex, &[f.depth, f.ms[0], f.ms[1]]);
            }
        }
        self.fbos.clear();
    }

    /// Read attachment `index` as bottom-up BGRA rows (GL's order; the frame blit takes
    /// them as they are, so there is no flip copy). Current context: any.
    #[cfg(test)]
    fn read_bgra(&mut self, index: u32) -> &[u8] {
        self.read_bgra_with(index, true)
    }

    /// [`Self::read_bgra`]; `resolve` false: a multisampled drawable's image was resolved
    /// just before (the present's zero-copy attempt) and is read as it is.
    fn read_bgra_with(&mut self, index: u32, resolve: bool) -> &[u8] {
        let (w, h) = (self.width as usize, self.height as usize);
        let fbo = current().map_or(0, |c| c.id);
        let fbo = self.present_fbo_with(fbo, index, resolve);
        self.pixels.resize(w * h * 4, 0);
        let buf = &mut self.pixels;
        // SAFETY: a context is current; buf holds w*h*4 bytes.
        unsafe {
            let (mut prev_read, mut prev_buf) = (0, 0);
            glGetIntegerv(GL_READ_FRAMEBUFFER_BINDING, &mut prev_read);
            glGetIntegerv(GL_READ_BUFFER, &mut prev_buf);
            glBindFramebuffer(GL_READ_FRAMEBUFFER, fbo);
            glReadBuffer(GL_COLOR_ATTACHMENT0 + index);
            glPixelStorei(GL_PACK_ALIGNMENT, 4);
            glPixelStorei(GL_PACK_ROW_LENGTH, 0);
            glReadPixels(
                0,
                0,
                self.width,
                self.height,
                GL_BGRA,
                GL_UNSIGNED_INT_8_8_8_8_REV,
                buf.as_mut_ptr().cast(),
            );
            glBindFramebuffer(GL_READ_FRAMEBUFFER, prev_read as GLuint);
            if prev_read != 0 {
                glReadBuffer(prev_buf as GLenum);
            }
        }
        &self.pixels
    }
}

/// Resolves colour attachment `index` of multisampled framebuffer `ms` into the same
/// attachment of `dst` (`w` x `h`), the whole image.
///
/// # Safety
/// A context is current; `ms` and `dst` are complete framebuffers of it.
unsafe fn resolve_samples(ms: GLuint, dst: GLuint, index: u32, w: i32, h: i32) {
    // SAFETY: per the contract.
    unsafe { resolve_rect(ms, dst, index, (0, 0, w, h)) }
}

/// Resolves rectangle (`x0`, `y0`)-(`x1`, `y1`) of colour attachment `index` of
/// multisampled framebuffer `ms` into the same place of `dst` (GL coordinates; the caller
/// clips it to the image). Every binding and state it changes is restored (the scissor test
/// and rasterizer discard would clip or drop the blit).
///
/// # Safety
/// A context is current; `ms` and `dst` are complete framebuffers of it.
unsafe fn resolve_rect(ms: GLuint, dst: GLuint, index: u32, rect: (i32, i32, i32, i32)) {
    // conditional rendering also discards blits: suspended around the resolve
    let cond = CONDITIONAL.with(|c| c.get());
    if cond.is_some() {
        // SAFETY: the context is current (contract).
        unsafe { glEndConditionalRender() };
    }
    // SAFETY: per the contract.
    unsafe { resolve_rect_now(ms, dst, index, rect) };
    if let Some((id, mode)) = cond {
        // SAFETY: as above: the app's own query and mode again.
        unsafe { glBeginConditionalRender(id, mode) };
    }
}

thread_local! {
    /// The app's conditional rendering on this thread's context (query, mode), between its
    /// glBeginConditionalRender and glEndConditionalRender (wrapped: `begin_conditional`).
    static CONDITIONAL: std::cell::Cell<Option<(GLuint, GLenum)>> =
        const { std::cell::Cell::new(None) };
}

/// glBeginConditionalRender, recorded so a resolve can suspend it.
///
/// # Safety
/// GL's contract for glBeginConditionalRender.
pub(crate) unsafe extern "C" fn begin_conditional(id: GLuint, mode: GLenum) {
    CONDITIONAL.with(|c| c.set(Some((id, mode))));
    // SAFETY: GL's contract (caller).
    unsafe { glBeginConditionalRender(id, mode) };
}

/// glEndConditionalRender, recorded.
///
/// # Safety
/// GL's contract for glEndConditionalRender.
pub(crate) unsafe extern "C" fn end_conditional() {
    CONDITIONAL.with(|c| c.set(None));
    // SAFETY: GL's contract (caller).
    unsafe { glEndConditionalRender() };
}

/// [`resolve_rect`] without the conditional-rendering suspension.
///
/// # Safety
/// As [`resolve_rect`].
unsafe fn resolve_rect_now(
    ms: GLuint,
    dst: GLuint,
    index: u32,
    (x0, y0, x1, y1): (i32, i32, i32, i32),
) {
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    // SAFETY: per the contract; everything changed is restored below.
    unsafe {
        let (mut prev_read, mut prev_draw, mut prev_buf) = (0, 0, 0);
        glGetIntegerv(GL_READ_FRAMEBUFFER_BINDING, &mut prev_read);
        glGetIntegerv(GL_FRAMEBUFFER_BINDING, &mut prev_draw);
        let scissor = glIsEnabled(GL_SCISSOR_TEST) != 0;
        let discard = glIsEnabled(GL_RASTERIZER_DISCARD) != 0;
        if scissor {
            glDisable(GL_SCISSOR_TEST);
        }
        if discard {
            glDisable(GL_RASTERIZER_DISCARD);
        }
        glBindFramebuffer(GL_READ_FRAMEBUFFER, ms);
        glGetIntegerv(GL_READ_BUFFER, &mut prev_buf);
        glReadBuffer(GL_COLOR_ATTACHMENT0 + index);
        glBindFramebuffer(GL_DRAW_FRAMEBUFFER, dst);
        glDrawBuffer(GL_COLOR_ATTACHMENT0 + index); // the resolve target's own state
        glBlitFramebuffer(
            x0,
            y0,
            x1,
            y1,
            x0,
            y0,
            x1,
            y1,
            GL_COLOR_BUFFER_BIT,
            GL_NEAREST,
        );
        glReadBuffer(prev_buf as GLenum);
        glBindFramebuffer(GL_READ_FRAMEBUFFER, prev_read as GLuint);
        glBindFramebuffer(GL_DRAW_FRAMEBUFFER, prev_draw as GLuint);
        if scissor {
            glEnable(GL_SCISSOR_TEST);
        }
        if discard {
            glEnable(GL_RASTERIZER_DISCARD);
        }
    }
}

/// Delete an entry's textures and renderbuffer (objects of its share group) and, when
/// `own`, its framebuffer object (the current context's).
///
/// # Safety
/// A context of the entry's share group is current (its own when `own`).
unsafe fn delete_entry(e: &CtxFbo, own: bool) {
    // SAFETY: per the contract.
    unsafe {
        if own && e.fbo != 0 {
            glDeleteFramebuffers(1, &e.fbo);
        }
        if own && e.resolve != 0 {
            glDeleteFramebuffers(1, &e.resolve);
        }
        glDeleteTextures(e.tex.len() as i32, e.tex.as_ptr());
        if e.depth != 0 {
            glDeleteRenderbuffers(1, &e.depth);
        }
        for rb in e.ms.iter().filter(|&&rb| rb != 0) {
            glDeleteRenderbuffers(1, rb);
        }
    }
}

/// Ensure `*slot` holds a framebuffer of `width` x `height` in the current context `ctx`
/// (recreated on resize; on a context of another share group, a new one). Returns its FBO
/// name in `ctx` (0 on failure). A draw or read binding of framebuffer 0 or of the context's
/// previous drawable framebuffer becomes this one, as opengl32 binds for framebuffer 0 (an
/// app's own framebuffer stays bound).
///
/// `flags`: bit 0 double-buffered; bits 8-15 the samples of a multisampled pixel format
/// (0 or 1: none), rendered into multisample renderbuffers and resolved at each present.
///
/// # Safety
/// `slot` points to a pointer that is null or came from this function. `ctx` is advisory:
/// the context current on this thread is used (0 when there is none).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_gl_fb_ensure(
    slot: *mut *mut c_void,
    width: i32,
    height: i32,
    ctx: *mut c_void,
    flags: i32,
) -> u32 {
    // The context current on this thread, whatever the caller passes (win32u's flush hands
    // the drawable's last context, which may be another thread's): every GL call below runs
    // in the current one. None current: nothing to do.
    let cur = CURRENT_CTX.with(|c| c.get()) as *mut c_void;
    if cur.is_null() {
        return 0;
    }
    let _ = ctx;
    // SAFETY: per the contract; cur is the live context current on this thread.
    let fbo = unsafe { fb_ensure(slot, width, height, cur, flags) };
    let Some(c) = current() else {
        return fbo;
    };
    if fbo != 0 {
        // SAFETY: ctx is current; framebuffer bindings only.
        unsafe {
            let (mut draw, mut read) = (0, 0);
            glGetIntegerv(GL_FRAMEBUFFER_BINDING, &mut draw);
            glGetIntegerv(GL_READ_FRAMEBUFFER_BINDING, &mut read);
            // framebuffer 0 (nothing in a windowless context) or the previous drawable's:
            // the new drawable's, as opengl32 binds for framebuffer 0 (win32u's own reads
            // and writes of a memory DC's bitmap come before opengl32 does)
            if draw == 0 || draw as GLuint == c.drawable_fbo {
                glBindFramebuffer(GL_DRAW_FRAMEBUFFER, fbo);
            }
            if read == 0 || read as GLuint == c.drawable_fbo {
                glBindFramebuffer(GL_READ_FRAMEBUFFER, fbo);
            }
        }
    }
    if trace_on() {
        let (mut draw, mut read) = (0, 0);
        // SAFETY: ctx is current.
        unsafe {
            glGetIntegerv(GL_FRAMEBUFFER_BINDING, &mut draw);
            glGetIntegerv(GL_READ_FRAMEBUFFER_BINDING, &mut read);
        }
        eprintln!(
            "vmm gl: ensure slot {slot:p} {width}x{height} ctx {} -> fbo {fbo} (was {}), bound draw {draw} read {read}",
            c.id, c.drawable_fbo
        );
    }
    c.drawable_fbo = fbo;
    c.drawable_resolve = (0, 0, 0);
    c.drawable_chain = false;
    if fbo != 0
        // SAFETY: the slot holds a cell (fb_ensure filled it or it came from the caller).
        && let Some(cell) = unsafe { fb_cell(*slot) }
    {
        if let Ok(mut cur) = current_anywhere().lock() {
            cur.insert(c.id, std::ptr::from_ref(cell) as usize);
        }
        let fb = lock(cell);
        if let Some(e) = fb.fbos.iter().find(|f| f.ctx == c.id && f.resolve != 0) {
            c.drawable_resolve = (e.resolve, fb.width, fb.height);
        }
        c.drawable_chain = fb.chain;
    }
    if fbo != 0 && !c.sized {
        c.sized = true;
        unsafe extern "C" {
            fn glViewport(x: i32, y: i32, w: i32, h: i32);
            fn glScissor(x: i32, y: i32, w: i32, h: i32);
        }
        // SAFETY: ctx is current.
        unsafe {
            glViewport(0, 0, width.max(1), height.max(1));
            glScissor(0, 0, width.max(1), height.max(1));
        }
    }
    fbo
}

/// [`vmm_gl_fb_ensure`] without the per-context bookkeeping.
///
/// # Safety
/// As [`vmm_gl_fb_ensure`]; `ctx` is the current context.
unsafe fn fb_ensure(
    slot: *mut *mut c_void,
    width: i32,
    height: i32,
    ctx: *mut c_void,
    flags: i32,
) -> u32 {
    let double = flags & 1 != 0;
    let samples = (flags >> 8) & 0xff;
    let samples = if samples > 1 { samples } else { 0 };
    let (width, height) = (width.max(1), height.max(1));
    // SAFETY: ctx is current (contract).
    let (_, id) = unsafe { ids_of(ctx) };
    // The slot is filled once, under a process-wide lock (two threads may ensure one new
    // drawable at once); the framebuffer itself is behind its own mutex (a drawable may be
    // current on several threads, each with its context).
    static SLOTS: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let created = {
        let _g = SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: per the contract.
        let cur = unsafe { *slot };
        if cur.is_null() {
            match Framebuffer::create(width, height, double, samples) {
                Some(fb) => {
                    // SAFETY: per the contract.
                    unsafe { *slot = Box::into_raw(Box::new(FbCell::new(fb))).cast() };
                    true
                }
                None => return 0,
            }
        } else {
            false
        }
    };
    // SAFETY: the slot holds a cell from above (contract).
    let Some(cell) = (unsafe { fb_cell(*slot) }) else {
        return 0;
    };
    let mut fb = lock(cell);
    if created {
        return fb.fbo_in(id);
    }
    {
        fb.prune();
        if (fb.width, fb.height, fb.double, fb.samples) != (width, height, double, samples) {
            if !fb.allocate(width, height, double, samples) {
                return 0;
            }
            // the zero-copy surfaces have the old size: this context's are deleted, other
            // contexts' framebuffers when they are next current and textures with their group
            #[cfg(all(feature = "gpu", target_os = "macos"))]
            for (c, g, mut z) in std::mem::take(&mut fb.zero_copy) {
                if c == id {
                    z.delete();
                } else {
                    let (tex, fbos) = z.take();
                    delete_fbos_in(c, &fbos);
                    delete_in_group(g, &tex, &[]);
                }
            }
        }
        fb.fbo_in(id)
    }
}

/// A drawable's framebuffer behind its lock (the `gl->fb` slot holds a pointer to one).
type FbCell = std::sync::Mutex<Framebuffer>;

/// The cell `p` points to.
///
/// # Safety
/// `p` is null or came from `vmm_gl_fb_ensure` and is not freed.
unsafe fn fb_cell<'a>(p: *mut c_void) -> Option<&'a FbCell> {
    // SAFETY: per the contract.
    unsafe { p.cast::<FbCell>().as_ref() }
}

/// Lock a drawable's framebuffer (a poisoned lock is taken over: the state is plain data).
fn lock(c: &FbCell) -> std::sync::MutexGuard<'_, Framebuffer> {
    c.lock().unwrap_or_else(|e| e.into_inner())
}

/// Free a drawable's framebuffer record: the current context's framebuffer object and the
/// textures and renderbuffers of its share group are deleted; the rest goes with the
/// contexts. `_ctx_is_current` is ignored (the current context decides).
///
/// # Safety
/// `fb` is null or came from `vmm_gl_fb_ensure`; not used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_gl_fb_free(fb: *mut c_void, _ctx_is_current: i32) {
    if fb.is_null() {
        return;
    }
    // SAFETY: per the contract (the last user: the drawable is being destroyed).
    let cell = unsafe { Box::from_raw(fb.cast::<FbCell>()) };
    let mut b = cell.into_inner().unwrap_or_else(|e| e.into_inner());
    if trace_on() {
        eprintln!(
            "vmmate gl: free {fb:p} (current group {}), fbos {:?}",
            CURRENT_GROUP.with(|g| g.get()),
            b.fbos.iter().map(|f| (f.ctx, f.fbo)).collect::<Vec<_>>()
        );
    }
    b.delete();
}

/// Where glDrawPixels / glCopyPixels put a `w` x `h` image: from the raster position of a
/// compatibility context (glRasterPos / glWindowPos), scaled by its pixel zoom (a negative
/// zoom flips); window (0, 0) unscaled for other contexts. None: the raster position is
/// invalid (nothing is drawn) or the image is empty after zooming.
fn raster_rect(w: i32, h: i32) -> Option<[i32; 4]> {
    let (pos, valid, zoom) = crate::glcompat::raster().unwrap_or(([0.0, 0.0], true, [1.0, 1.0]));
    if !valid {
        return None;
    }
    // pixel i covers [xr + zx * i, xr + zx * (i + 1)): rounded ends, so a raster position of
    // 99.99999 from the matrices lands on 100 (as Mesa rounds it)
    let x0 = pos[0].round() as i32;
    let y0 = pos[1].round() as i32;
    let x1 = (pos[0] + w as f32 * zoom[0]).round() as i32;
    let y1 = (pos[1] + h as f32 * zoom[1]).round() as i32;
    (x0 != x1 && y0 != y1).then_some([x0, y0, x1, y1])
}

/// glBlitFramebuffer of the colour buffer: `w` x `h` from (sx, sy) into rectangle `d`
/// (x0, y0, x1, y1; scaled, flipped when reversed), nearest filtering.
///
/// # Safety
/// A context is current.
unsafe fn blit_into(sx: i32, sy: i32, w: i32, h: i32, d: [i32; 4]) {
    const GL_COLOR_BUFFER_BIT: u32 = 0x4000;
    const GL_NEAREST: GLenum = 0x2600;
    unsafe extern "C" {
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
    }
    // SAFETY: per the contract.
    unsafe {
        glBlitFramebuffer(
            sx,
            sy,
            sx.saturating_add(w),
            sy.saturating_add(h),
            d[0],
            d[1],
            d[2],
            d[3],
            GL_COLOR_BUFFER_BIT,
            GL_NEAREST,
        )
    };
}

unsafe extern "C" {
    fn glGenTextures(n: i32, ids: *mut GLuint);
    fn glDeleteTextures(n: i32, ids: *const GLuint);
    fn glBindTexture(target: GLenum, id: GLuint);
    fn glTexParameteri(target: GLenum, pname: GLenum, v: GLint);
    fn glTexImage2D(
        target: GLenum,
        level: GLint,
        internal: GLint,
        w: i32,
        h: i32,
        border: GLint,
        format: GLenum,
        ty: GLenum,
        data: *const c_void,
    );
    fn glFramebufferTexture2D(
        target: GLenum,
        attach: GLenum,
        textarget: GLenum,
        tex: GLuint,
        level: GLint,
    );
    /// Apple's own entry points, for its 2.1 legacy contexts (`VMMATE_GL_LEGACY=apple`),
    /// which have them.
    #[link_name = "glDrawPixels"]
    fn apple_draw_pixels(w: i32, h: i32, format: GLenum, ty: GLenum, data: *const c_void);
    #[link_name = "glCopyPixels"]
    fn apple_copy_pixels(x: i32, y: i32, w: i32, h: i32, ty: GLenum);
}

/// The current context is Apple's 2.1 legacy one (it has the real pixel operations).
fn legacy_current() -> bool {
    current().is_some_and(|c| c.mode == MODE_LEGACY)
}

/// glDrawPixels over the 4.1 core profile (which has none; Apple's entry point only
/// raises an error there): the image goes into a temporary texture (glTexImage2D honours
/// the app's unpack state and a bound pixel-unpack buffer) and is blitted into the draw
/// framebuffer (framebuffer 0: the drawable's). win32u writes a memory DC's
/// bitmap into its GL drawable this way; legacy apps call it too. Colour images in RGBA,
/// BGRA, RGB or BGR only (index, depth and stencil images are ignored), placed at the raster
/// position and scaled by the pixel zoom of a compatibility context (`raster_rect`). Apple's
/// 2.1 legacy contexts get Apple's own.
///
/// # Safety
/// GL's contract for glDrawPixels (`data` covers the image, or is an offset into a bound
/// pixel-unpack buffer).
pub(crate) unsafe extern "C" fn draw_pixels(
    width: i32,
    height: i32,
    format: GLenum,
    ty: GLenum,
    data: *const c_void,
) {
    const GL_TEXTURE_2D: GLenum = 0x0DE1;
    const GL_TEXTURE_BINDING_2D: GLenum = 0x8069;
    const GL_RGBA: GLenum = 0x1908;
    const GL_RGB: GLenum = 0x1907;
    const GL_BGR: GLenum = 0x80E0;
    const GL_NEAREST: GLenum = 0x2600;
    const GL_TEXTURE_MIN_FILTER: GLenum = 0x2801;
    if legacy_current() {
        // SAFETY: GL's contract (the caller's).
        unsafe { apple_draw_pixels(width, height, format, ty, data) };
        return;
    }
    if width <= 0 || height <= 0 || !matches!(format, GL_RGBA | GL_BGRA | GL_RGB | GL_BGR) {
        return;
    }
    let Some(dest) = raster_rect(width, height) else {
        return;
    };
    // SAFETY: a context is current (a GL error otherwise); the temporary objects are made,
    // used and deleted; the bindings are restored.
    unsafe {
        let (mut prev_tex, mut prev_read, mut prev_buf, mut prev_draw) = (0, 0, 0, 0);
        glGetIntegerv(GL_TEXTURE_BINDING_2D, &mut prev_tex);
        glGetIntegerv(GL_READ_FRAMEBUFFER_BINDING, &mut prev_read);
        glGetIntegerv(GL_READ_BUFFER, &mut prev_buf);
        glGetIntegerv(GL_FRAMEBUFFER_BINDING, &mut prev_draw);
        // framebuffer 0 is the drawable's (win32u writes a memory DC's bitmap right after
        // make-current, before opengl32 binds the drawable's framebuffer)
        let target = drawable_fbo();
        let rebind = prev_draw == 0 && target != 0;
        if trace_on() {
            eprintln!(
                "vmm gl: DrawPixels {width}x{height} bound draw {prev_draw} read {prev_read}, drawable {target}"
            );
        }
        if rebind {
            glBindFramebuffer(GL_DRAW_FRAMEBUFFER, target);
        }
        let (mut tex, mut fbo) = (0, 0);
        glGenTextures(1, &mut tex);
        glBindTexture(GL_TEXTURE_2D, tex);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST as GLint);
        glTexImage2D(
            GL_TEXTURE_2D,
            0,
            GL_RGBA8 as GLint,
            width,
            height,
            0,
            format,
            ty,
            data,
        );
        glGenFramebuffers(1, &mut fbo);
        glBindFramebuffer(GL_READ_FRAMEBUFFER, fbo);
        glFramebufferTexture2D(
            GL_READ_FRAMEBUFFER,
            GL_COLOR_ATTACHMENT0,
            GL_TEXTURE_2D,
            tex,
            0,
        );
        glReadBuffer(GL_COLOR_ATTACHMENT0);
        blit_into(0, 0, width, height, dest);
        if trace_on() {
            unsafe extern "C" {
                fn glGetError() -> GLenum;
                fn glIsEnabled(cap: GLenum) -> u8;
            }
            let mut sc = [0; 4];
            glGetIntegerv(0x0C10, sc.as_mut_ptr());
            eprintln!(
                "vmm gl: DrawPixels blit error {:#x}, draw status {:#x} read status {:#x}, scissor {} {sc:?}",
                glGetError(),
                glCheckFramebufferStatus(GL_DRAW_FRAMEBUFFER),
                glCheckFramebufferStatus(GL_READ_FRAMEBUFFER),
                glIsEnabled(0x0C11)
            );
        }
        glBindFramebuffer(GL_READ_FRAMEBUFFER, prev_read as GLuint);
        if prev_read != 0 {
            glReadBuffer(prev_buf as GLenum);
        }
        if rebind {
            glBindFramebuffer(GL_DRAW_FRAMEBUFFER, 0);
        }
        glBindTexture(GL_TEXTURE_2D, prev_tex as GLuint);
        glDeleteFramebuffers(1, &fbo);
        glDeleteTextures(1, &tex);
    }
}

/// Reads of a multisampled drawable's framebuffer 0 read its resolved image, as Windows
/// drivers resolve implicitly (a multisample framebuffer object refuses glReadPixels,
/// glCopyTex(Sub)Image and a scaled or format-changing glBlitFramebuffer with
/// GL_INVALID_OPERATION). When the read framebuffer is the current context's multisampled
/// drawable: resolves rectangle (`x0`, `y0`)-(`x1`, `y1`) of its read buffer (clipped to the
/// image; only what the read covers) into the resolve framebuffer, binds that for reading
/// with the same read buffer and returns the read binding to restore afterwards. None:
/// nothing to do (the read goes to whatever is bound).
///
/// # Safety
/// A context is current on this thread (none: None).
unsafe fn resolved_read(x0: i32, y0: i32, x1: i32, y1: i32) -> Option<GLuint> {
    let c = current()?;
    let (resolve, w, h) = c.drawable_resolve;
    if resolve == 0 {
        return None;
    }
    // SAFETY: the context is current; bindings changed here are restored by the caller.
    unsafe {
        let (mut read, mut buf) = (0, 0);
        glGetIntegerv(GL_READ_FRAMEBUFFER_BINDING, &mut read);
        if read as GLuint != c.drawable_fbo {
            return None;
        }
        glGetIntegerv(GL_READ_BUFFER, &mut buf);
        let index = (buf as GLenum).wrapping_sub(GL_COLOR_ATTACHMENT0);
        if index >= 2 {
            return None;
        }
        // A zero-blit chain's front buffer is the surface presented last: the resolve target's
        // attachment 0 holds that image, resolved, and may still be on screen (the feed reads
        // it). The front samples (ms[0]) are never presented: read the surface as it is.
        if index == 0 && c.drawable_chain {
            glBindFramebuffer(GL_READ_FRAMEBUFFER, resolve);
            glReadBuffer(buf as GLenum);
            return Some(read as GLuint);
        }
        let (lo_x, hi_x) = (x0.min(x1).clamp(0, w), x0.max(x1).clamp(0, w));
        let (lo_y, hi_y) = (y0.min(y1).clamp(0, h), y0.max(y1).clamp(0, h));
        resolve_rect(c.drawable_fbo, resolve, index, (lo_x, lo_y, hi_x, hi_y));
        glBindFramebuffer(GL_READ_FRAMEBUFFER, resolve);
        glReadBuffer(buf as GLenum);
        Some(read as GLuint)
    }
}

/// Restores the read binding [`resolved_read`] changed.
///
/// # Safety
/// A context is current on this thread.
unsafe fn end_resolved_read(prev: Option<GLuint>) {
    if let Some(read) = prev {
        // SAFETY: the context is current.
        unsafe { glBindFramebuffer(GL_READ_FRAMEBUFFER, read) };
    }
}

/// glReadPixels through [`resolved_read`].
///
/// # Safety
/// GL's contract for glReadPixels.
pub(crate) unsafe extern "C" fn read_pixels(
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    format: GLenum,
    ty: GLenum,
    out: *mut c_void,
) {
    // SAFETY: GL's contract (caller).
    unsafe {
        let prev = resolved_read(x, y, x.saturating_add(width), y.saturating_add(height));
        glReadPixels(x, y, width, height, format, ty, out);
        end_resolved_read(prev);
    }
}

/// glCopyTexImage2D through [`resolved_read`] (old games copy framebuffer 0 into textures
/// for effects).
///
/// # Safety
/// GL's contract for glCopyTexImage2D.
#[allow(clippy::too_many_arguments, reason = "GL's own signature")]
pub(crate) unsafe extern "C" fn copy_tex_image_2d(
    target: GLenum,
    level: GLint,
    internal: GLenum,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    border: GLint,
) {
    // SAFETY: GL's contract (caller).
    unsafe {
        let prev = resolved_read(x, y, x.saturating_add(w), y.saturating_add(h));
        glCopyTexImage2D(target, level, internal, x, y, w, h, border);
        end_resolved_read(prev);
    }
}

/// glCopyTexSubImage2D through [`resolved_read`].
///
/// # Safety
/// GL's contract for glCopyTexSubImage2D.
#[allow(clippy::too_many_arguments, reason = "GL's own signature")]
pub(crate) unsafe extern "C" fn copy_tex_sub_image_2d(
    target: GLenum,
    level: GLint,
    xoff: i32,
    yoff: i32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) {
    // SAFETY: GL's contract (caller).
    unsafe {
        let prev = resolved_read(x, y, x.saturating_add(w), y.saturating_add(h));
        glCopyTexSubImage2D(target, level, xoff, yoff, x, y, w, h);
        end_resolved_read(prev);
    }
}

/// glCopyTexSubImage3D through [`resolved_read`].
///
/// # Safety
/// GL's contract for glCopyTexSubImage3D.
#[allow(clippy::too_many_arguments, reason = "GL's own signature")]
pub(crate) unsafe extern "C" fn copy_tex_sub_image_3d(
    target: GLenum,
    level: GLint,
    xoff: i32,
    yoff: i32,
    zoff: i32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) {
    // SAFETY: GL's contract (caller).
    unsafe {
        let prev = resolved_read(x, y, x.saturating_add(w), y.saturating_add(h));
        glCopyTexSubImage3D(target, level, xoff, yoff, zoff, x, y, w, h);
        end_resolved_read(prev);
    }
}

/// glCopyTexImage1D through [`resolved_read`].
///
/// # Safety
/// GL's contract for glCopyTexImage1D.
pub(crate) unsafe extern "C" fn copy_tex_image_1d(
    target: GLenum,
    level: GLint,
    internal: GLenum,
    x: i32,
    y: i32,
    w: i32,
    border: GLint,
) {
    // SAFETY: GL's contract (caller).
    unsafe {
        let prev = resolved_read(x, y, x.saturating_add(w), y.saturating_add(1));
        glCopyTexImage1D(target, level, internal, x, y, w, border);
        end_resolved_read(prev);
    }
}

/// glCopyTexSubImage1D through [`resolved_read`].
///
/// # Safety
/// GL's contract for glCopyTexSubImage1D.
pub(crate) unsafe extern "C" fn copy_tex_sub_image_1d(
    target: GLenum,
    level: GLint,
    xoff: i32,
    x: i32,
    y: i32,
    w: i32,
) {
    // SAFETY: GL's contract (caller).
    unsafe {
        let prev = resolved_read(x, y, x.saturating_add(w), y.saturating_add(1));
        glCopyTexSubImage1D(target, level, xoff, x, y, w);
        end_resolved_read(prev);
    }
}

/// glBlitFramebuffer through [`resolved_read`] (a multisample source allows only an
/// unscaled blit of the same format; a resolved one allows any).
///
/// # Safety
/// GL's contract for glBlitFramebuffer.
#[allow(clippy::too_many_arguments, reason = "GL's own signature")]
pub(crate) unsafe extern "C" fn blit_framebuffer(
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
) {
    // SAFETY: GL's contract (caller).
    unsafe {
        // only colour reads come from the resolve target (it has no depth or stencil)
        let prev = if mask == GL_COLOR_BUFFER_BIT {
            // a linear filter reads one texel beyond the rectangle's edges
            let m = i32::from(filter == 0x2601);
            let (x0, x1) = (sx0.min(sx1) - m, sx0.max(sx1) + m);
            let (y0, y1) = (sy0.min(sy1) - m, sy0.max(sy1) + m);
            resolved_read(x0, y0, x1, y1)
        } else {
            None
        };
        glBlitFramebuffer(sx0, sy0, sx1, sy1, dx0, dy0, dx1, dy1, mask, filter);
        end_resolved_read(prev);
    }
}

/// glCopyPixels(GL_COLOR) over the 4.1 core profile (none there): the read framebuffer's
/// rectangle is blitted into the draw framebuffer at the raster position, scaled by the pixel
/// zoom (`raster_rect`); framebuffer 0 is the drawable's. Depth and stencil copies are
/// ignored; a copy
/// onto an overlapping rectangle of the same buffer is undefined (a blit's rule). Apple's
/// 2.1 legacy contexts get Apple's own.
///
/// # Safety
/// GL's contract for glCopyPixels.
pub(crate) unsafe extern "C" fn copy_pixels(x: i32, y: i32, width: i32, height: i32, ty: GLenum) {
    const GL_COLOR: GLenum = 0x1800;
    if legacy_current() {
        // SAFETY: GL's contract (the caller's); a multisampled framebuffer 0 is read
        // resolved, as below.
        unsafe {
            let prev = resolved_read(x, y, x.saturating_add(width), y.saturating_add(height));
            apple_copy_pixels(x, y, width, height, ty);
            end_resolved_read(prev);
        }
        return;
    }
    if width <= 0 || height <= 0 || ty != GL_COLOR {
        return;
    }
    let Some(dest) = raster_rect(width, height) else {
        return;
    };
    // SAFETY: a context is current (a GL error otherwise); bindings restored.
    unsafe {
        let (mut read, mut draw) = (0, 0);
        glGetIntegerv(GL_READ_FRAMEBUFFER_BINDING, &mut read);
        glGetIntegerv(GL_FRAMEBUFFER_BINDING, &mut draw);
        let fbo = drawable_fbo();
        if read == 0 && fbo != 0 {
            glBindFramebuffer(GL_READ_FRAMEBUFFER, fbo);
        }
        if draw == 0 && fbo != 0 {
            glBindFramebuffer(GL_DRAW_FRAMEBUFFER, fbo);
        }
        // a multisampled framebuffer 0: read from its resolved image (a zoomed blit of a
        // multisample source is refused)
        let prev = resolved_read(x, y, x.saturating_add(width), y.saturating_add(height));
        blit_into(x, y, width, height, dest);
        end_resolved_read(prev);
        if read == 0 && fbo != 0 {
            glBindFramebuffer(GL_READ_FRAMEBUFFER, 0);
        }
        if draw == 0 && fbo != 0 {
            glBindFramebuffer(GL_DRAW_FRAMEBUFFER, 0);
        }
    }
}

/// wglBindTexImageARB of a pbuffer: copy its colour buffer `index` (0 front, 1 back) into
/// level 0 of the texture bound to `target` (2D or rectangle) in the current context, as
/// `internal_format`, from any context (the colour buffers are IOSurfaces every context
/// sees). 0 with no current context, an unsupported target, or a framebuffer that cannot be
/// completed here.
///
/// # Safety
/// `fb` is null or came from `vmm_gl_fb_ensure`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_gl_fb_copy_to_texture(
    fb: *mut c_void,
    target: u32,
    internal_format: u32,
    index: u32,
) -> i32 {
    const GL_TEXTURE_2D: GLenum = 0x0DE1;
    // SAFETY: per the contract.
    let Some(cell) = (unsafe { fb_cell(fb) }) else {
        return 0;
    };
    let mut fb = lock(cell);
    let Some(ctx) = current().map(|c| c.id) else {
        return 0;
    };
    if !matches!(target, GL_TEXTURE_2D | GL_TEXTURE_RECTANGLE) {
        return 0;
    }
    let fbo = fb.fbo_in(ctx);
    if fbo == 0 {
        return 0;
    }
    let attachment = if fb.double { index.min(1) } else { 0 };
    // SAFETY: the current context's framebuffer of the drawable; bindings restored.
    unsafe {
        let (mut prev_read, mut prev_buf) = (0, 0);
        glGetIntegerv(GL_READ_FRAMEBUFFER_BINDING, &mut prev_read);
        glGetIntegerv(GL_READ_BUFFER, &mut prev_buf);
        glBindFramebuffer(GL_READ_FRAMEBUFFER, fbo);
        glReadBuffer(GL_COLOR_ATTACHMENT0 + attachment);
        glCopyTexImage2D(target, 0, internal_format, 0, 0, fb.width, fb.height, 0);
        glBindFramebuffer(GL_READ_FRAMEBUFFER, prev_read as GLuint);
        if prev_read != 0 {
            glReadBuffer(prev_buf as GLenum);
        } else {
            // fbo's own read buffer back to the drawable's default
            glBindFramebuffer(GL_READ_FRAMEBUFFER, fbo);
            glReadBuffer(GL_COLOR_ATTACHMENT0 + fb.current_index());
            glBindFramebuffer(GL_READ_FRAMEBUFFER, 0);
        }
    }
    1
}

/// The frame metrics of this process's GL presents (docs/designs/frame-metrics.md): one
/// session for every GL window of the process, from the environment on first use (None:
/// neither `VMMATE_PERF_DIR` nor the HUD is set, and a present costs one check).
fn gl_perf() -> Option<&'static std::sync::Mutex<crate::perf::Perf>> {
    static P: std::sync::OnceLock<Option<std::sync::Mutex<crate::perf::Perf>>> =
        std::sync::OnceLock::new();
    P.get_or_init(|| crate::perf::Perf::from_env().map(std::sync::Mutex::new))
        .as_ref()
}

/// Monotonic nanoseconds for the GL frame metrics (one origin per process).
fn gl_mono_ns() -> u64 {
    static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    T0.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64
}

/// Records a GL present of top-level window `root` (after its pacing: the time the frame
/// goes out) and returns the window's HUD text when the HUD is on.
fn gl_perf_present(root: u64, sync: u32) -> Option<String> {
    let mut p = gl_perf()?.lock().ok()?;
    p.present(root, sync, gl_mono_ns());
    p.hud(root).map(str::to_string)
}

/// Present: copy the just-finished buffer (the back buffer when double-buffered) into the
/// frame of top-level window `root`, with the drawable's client origin at screen
/// position (`screen_x`, `screen_y`). A double-buffered drawable with swap interval
/// `interval` != 0 shows at most one frame per `|interval|` refreshes (the call sleeps
/// until the frame is due; a negative interval, adaptive vsync, never waits more).
///
/// # Safety
/// `fb` came from `vmm_gl_fb_ensure` and a context of its share group is current on this
/// thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_gl_present(
    fb: *mut c_void,
    root: u64,
    screen_x: i32,
    screen_y: i32,
    interval: i32,
) {
    if fb.is_null() {
        return;
    }
    crate::renderqos::frame_thread();
    // SAFETY: per the contract.
    let Some(cell) = (unsafe { fb_cell(fb) }) else {
        return;
    };
    if current().is_none() {
        return;
    }
    let (double, pacer, size) = {
        let fb = lock(cell);
        (fb.double, fb.pacer.clone(), (fb.width, fb.height))
    };
    // A winemac desktop window with a Metal layer (display "desktop", winemac's GL driver
    // delegated to this one): drawn there, paced by the layer's feed
    // and the display like the Direct3D layer presents instead of the virtual refresh.
    #[cfg(all(feature = "gpu", target_os = "macos"))]
    let layer = crate::gpu::window_layer(root);
    #[cfg(not(all(feature = "gpu", target_os = "macos")))]
    let layer: Option<()> = None;
    if double
        && layer.is_none()
        && let Ok(mut pacer) = pacer.lock()
    {
        pacer.pace(interval.unsigned_abs(), std::time::Instant::now(), |d| {
            let on = vmmate_bstats::unix::open_from_env(vmmate_bstats::module::DISPLAY);
            crate::pace::paced_sleep(d, on, count);
        });
    }
    // A single-buffered drawable on a layer presents at every glFlush: at most one present
    // per refresh goes out now, a later flush within it is presented by the deferred-flush
    // thread when the refresh ends (glpresent.rs `defer_flush`), so the last one always shows.
    #[cfg(all(feature = "gpu", target_os = "macos"))]
    if !double
        && let Some(l) = &layer
        && !crate::glpresent::flush_due(l)
    {
        let id = lock(cell).surfaces.first().map(ColourSurface::id);
        if let Some(id) = id {
            crate::glpresent::defer_flush(l, id);
        }
        return;
    }
    // frame_stats and the HUD, keyed by the top-level window as Direct3D presents are keyed by
    // their device window (a single-buffered drawable is never paced: sync 0)
    let hud = gl_perf_present(root, if double { interval.unsigned_abs() } else { 0 });
    count(vmmate_bstats::col::PRESENT, 1);
    count(
        vmmate_bstats::col::PRESENT_BYTES,
        size.0.max(0) as u64 * size.1.max(0) as u64 * 4,
    );
    // Zero-blit (VMMATE_GL_ZEROBLIT=1): the back surface itself goes to the layer's feed; the
    // next back surface's last use by the feed and the vsync wait are waited for here,
    // outside the framebuffer's lock.
    #[cfg(all(feature = "gpu", target_os = "macos"))]
    if double
        && let Some(l) = &layer
        && crate::glpresent::zero_blit_on()
    {
        // the surface this present makes the back buffer must be free of the feed first
        let next = lock(cell).next_back_idle();
        let (waited, idle) = next.wait();
        count(vmmate_bstats::col::GL_WAIT_NS, waited.as_nanos() as u64);
        // SAFETY: a context of the drawable's share group is current (contract).
        if idle && let Some(wait) = unsafe { zero_blit_present(cell, l, interval.unsigned_abs()) } {
            wait.wait();
            return;
        }
    }
    // the zero-copy surface's previous copy is waited for here, outside the framebuffer's
    // lock (up to 1 s on a stalled GPU; the present checks again under it)
    #[cfg(all(feature = "gpu", target_os = "macos"))]
    {
        let ctx = current().map_or(0, |c| c.id);
        let pending = lock(cell)
            .zero_copy
            .iter()
            .find(|(c, _, _)| *c == ctx)
            .and_then(|(_, _, z)| z.pending());
        if let Some((n, done)) = pending {
            let t0 = std::time::Instant::now();
            done.wait(n, std::time::Duration::from_secs(1));
            count(
                vmmate_bstats::col::GL_WAIT_NS,
                t0.elapsed().as_nanos() as u64,
            );
        }
    }
    let mut guard = lock(cell);
    let fb = &mut *guard;
    // a multisampled drawable's image is resolved once per present (`resolved`)
    #[cfg(not(all(feature = "gpu", target_os = "macos")))]
    let resolved = false;
    #[cfg(all(feature = "gpu", target_os = "macos"))]
    let resolved = {
        let ctx = current().map_or(0, |c| c.id);
        let size = (fb.width, fb.height);
        let index = fb.current_index();
        let fbo = fb.present_fbo(ctx, index);
        let resolved = fbo != 0;
        let i = match fb.zero_copy.iter().position(|(c, _, _)| *c == ctx) {
            Some(i) => i,
            None => {
                let group = CURRENT_GROUP.with(|g| g.get());
                fb.zero_copy.push((ctx, group, Default::default()));
                fb.zero_copy.len() - 1
            }
        };
        let sync = if double { interval.unsigned_abs() } else { 0 };
        let presented = if fbo != 0 {
            // SAFETY: the context is current (contract); fbo is this complete framebuffer.
            unsafe {
                fb.zero_copy[i].2.present(
                    fbo,
                    index,
                    size,
                    match &layer {
                        Some(l) => crate::glpresent::Dest::Layer(l, sync),
                        None => crate::glpresent::Dest::Frame {
                            root,
                            origin: (screen_x, screen_y),
                            hud: hud.clone(),
                        },
                    },
                )
            }
        } else {
            None
        };
        // A desktop window's layer without zero copy (no IOSurface in this context, a
        // failure): the read-back pixels go through the layer's feed instead (there is no
        // frame behind the window to blit them into).
        let presented = presented.or_else(|| {
            let l = layer.as_ref()?;
            let (w, h, index) = (fb.width as u32, fb.height as u32, fb.current_index());
            crate::glpresent::present_layer_pixels(
                l,
                (w, h),
                fb.read_bgra_with(index, !resolved),
                sync,
            )
        });
        if let Some(wait) = presented {
            count(vmmate_bstats::col::GL_COPIES, 1);
            // a vsync wait for the layer's feed, without the framebuffer's lock
            drop(guard);
            wait.wait();
            return;
        }
        if layer.is_some() {
            return; // not shown this time (logged once)
        }
        resolved
    };
    let (w, h) = (fb.width as u32, fb.height as u32);
    let bgra = fb.read_bgra_with(fb.current_index(), !resolved);
    count(vmmate_bstats::col::GL_COPIES, 1);
    if let Some(text) = hud {
        // the HUD goes into a copy of the read-back image (bottom-up rows: drawn into the
        // top rows of the image as shown); opt-in, so the copy costs nothing by default
        let mut px = bgra.to_vec();
        let (wu, hu) = (w as usize, h as usize);
        if px.len() >= wu * hu * 4 && wu > 0 && hu > 0 {
            flip_rows(&mut px, wu * 4, hu);
            crate::hud::draw(&mut px, wu * 4, wu, hu, 4, 4, &text);
            crate::registry_blit(root, screen_x, screen_y, w, h, &px, false);
            return;
        }
    }
    crate::registry_blit(root, screen_x, screen_y, w, h, bgra, true);
}

/// Bumps boundary counter `c` by `n` (`VMMATE_BOUNDARY_STATS=1`; one atomic load otherwise).
fn count(c: usize, n: u64) {
    if vmmate_bstats::unix::open_from_env(vmmate_bstats::module::DISPLAY) {
        vmmate_bstats::unix::add(c, n);
    }
}

/// A zero-blit present of drawable `cell` into window layer `layer` (glpresent.rs): the
/// drawable becomes a chain of 3 surfaces on first use; the finished back surface (resolved
/// when multisampled) is flushed and posted to the layer's feed, drawn upside down, and the
/// next surface (free of the feed: the caller waited, `Framebuffer::next_back_idle`) becomes
/// the back buffer (the one just posted the front). Returns the vsync wait, for the caller
/// after the framebuffer's lock. None: not presented (no chain, no feed, a failure), and
/// nothing moved: the caller presents by copy instead.
///
/// # Safety
/// A context of the drawable's share group is current on this thread.
#[cfg(all(feature = "gpu", target_os = "macos"))]
unsafe fn zero_blit_present(
    cell: &FbCell,
    layer: &std::sync::Arc<vmmate_metal::MetalLayer>,
    sync_interval: u32,
) -> Option<vmmate_gpu::FeedWait> {
    unsafe extern "C" {
        fn glFlush();
    }
    let ctx = current().map_or(0, |c| c.id);
    let mut guard = lock(cell);
    let fb = &mut *guard;
    if !fb.grow_chain() {
        return None;
    }
    let index = fb.current_index();
    if fb.present_fbo(ctx, index) == 0 || !fb.chain_bound(ctx) {
        return None;
    }
    // Another context of the drawable current on another thread may be drawing into the back
    // surface right now: copy (as today) rather than hand over a surface still being drawn.
    if let Some(c) = current() {
        c.drawable_chain = true;
    }
    let me = std::ptr::from_ref(cell) as usize;
    let elsewhere = current_anywhere()
        .lock()
        .ok()
        .is_some_and(|cur| cur.iter().any(|(&c, &d)| c != ctx && d == me));
    if elsewhere {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            eprintln!("winemagic: GL zero-blit: drawable current in two contexts, copying")
        });
        return None;
    }
    // SAFETY: a context is current (contract). Orders the app's draws before the feed's
    // reads of the surface.
    unsafe { glFlush() };
    let mut ids = [0u32; 3];
    for (id, s) in ids.iter_mut().zip(&fb.surfaces) {
        *id = s.id();
    }
    let n = fb.surfaces.len().min(ids.len());
    let back = fb.surface_of(index as usize);
    let generation = fb.generation;
    let wait = match fb
        .zero_blit
        .post(layer, (generation, &ids[..n]), back, sync_interval)
    {
        Ok(w) => w,
        Err(e) => {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| eprintln!("winemagic: GL zero-blit present failed: {e}"));
            return None;
        }
    };
    fb.rot = (fb.rot + 1) % fb.surfaces.len();
    // this context's attachments move now; other contexts' when they are next current
    fb.fbo_in(ctx);
    Some(wait)
}

/// Reverses the order of the first `rows` rows of `pitch` bytes in `px` (bottom-up to top-down).
fn flip_rows(px: &mut [u8], pitch: usize, rows: usize) {
    for y in 0..rows / 2 {
        let (top, rest) = px.split_at_mut((rows - 1 - y) * pitch);
        top[y * pitch..(y + 1) * pitch].swap_with_slice(&mut rest[..pitch]);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    unsafe extern "C" {
        fn glGetError() -> GLenum;
        fn glIsFramebuffer(fbo: GLuint) -> u8;
        fn glGetTexImage(target: GLenum, level: GLint, fmt: GLenum, ty: GLenum, out: *mut c_void);
        fn glClearColor(r: f32, g: f32, b: f32, a: f32);
        fn glClear(mask: u32);
        fn glEnable(cap: u32);
        fn glDisable(cap: u32);
        fn glScissor(x: i32, y: i32, w: i32, h: i32);
    }

    /// Runs natively on the Mac (no Wine): windowless core context, FBO, clear, readback.
    /// The framebuffer of a test's slot, locked (drop it before the next ensure).
    pub(crate) fn fb_of(slot: *mut c_void) -> std::sync::MutexGuard<'static, Framebuffer> {
        // SAFETY: the tests' slots come from vmm_gl_fb_ensure and are freed last.
        lock(unsafe { fb_cell(slot) }.expect("framebuffer"))
    }

    #[test]
    fn flip_rows_reverses_row_order() {
        for rows in 0..5usize {
            let mut px: Vec<u8> = (0..rows as u8).flat_map(|r| [r; 3]).collect();
            flip_rows(&mut px, 3, rows);
            let want: Vec<u8> = (0..rows as u8).rev().flat_map(|r| [r; 3]).collect();
            assert_eq!(px, want, "{rows} rows");
        }
    }

    #[test]
    fn offscreen_core_context_renders_and_reads_back_bottom_up() {
        vmmate_gpulock::gpu_test_guard!();
        // SAFETY: no share context; ctx is ours.
        let ctx = unsafe { vmm_gl_context_create(1, std::ptr::null_mut()) };
        assert!(!ctx.is_null(), "no accelerated CGL context");
        // SAFETY: ctx is the live context just created above.
        assert_eq!(unsafe { vmm_gl_make_current(ctx) }, 1);
        let mut slot = std::ptr::null_mut();
        // SAFETY: ctx is current; slot is a valid out-pointer.
        let fbo = unsafe { vmm_gl_fb_ensure(&mut slot, 4, 2, ctx, 1) };
        assert_ne!(fbo, 0);
        // SAFETY: context current. No glDrawBuffer: the default must be the back buffer.
        unsafe {
            glBindFramebuffer(GL_FRAMEBUFFER, fbo);
            glClearColor(1.0, 0.0, 1.0, 1.0);
            glClear(0x4000);
            // The top row (GL y = 1) green.
            glEnable(0x0C11);
            glScissor(0, 1, 4, 1);
            glClearColor(0.0, 1.0, 0.0, 1.0);
            glClear(0x4000);
            glDisable(0x0C11);
            glBindFramebuffer(GL_FRAMEBUFFER, 0);
        }
        // SAFETY: slot came from vmm_gl_fb_ensure.
        let px = {
            let mut f = fb_of(slot);
            let i = f.current_index();
            f.read_bgra(i).to_vec()
        };
        assert_eq!(px.len(), 4 * 2 * 4);
        assert_eq!(&px[..4], &[255, 0, 255, 255]); // bottom row first: magenta (B, G, R, A)
        assert_eq!(&px[16..20], &[0, 255, 0, 255]); // then the top row: green
        // Same size + context: same FBO; resize: new one.
        // SAFETY: as above.
        assert_eq!(unsafe { vmm_gl_fb_ensure(&mut slot, 4, 2, ctx, 1) }, fbo);
        // SAFETY: ctx is still current; slot holds the framebuffer ensure returned.
        assert_ne!(unsafe { vmm_gl_fb_ensure(&mut slot, 8, 8, ctx, 1) }, 0);
        // SAFETY: slot from ensure; context current.
        unsafe { vmm_gl_fb_free(slot, 1) };
        // SAFETY: making no context current is always valid.
        assert_eq!(unsafe { vmm_gl_make_current(std::ptr::null_mut()) }, 1);
        // SAFETY: not current anywhere now.
        unsafe { vmm_gl_context_destroy(ctx) };
    }

    /// WGL_ARB_multisample (gfx-v1 review): a drawable of a 4x pixel format renders into
    /// multisample renderbuffers (GL_SAMPLES of framebuffer 0 is > 1), a triangle's diagonal
    /// edge resolves to partly covered pixels at the present's read, and glReadPixels of
    /// framebuffer 0 (the layer's wrapper) reads the resolved image without an error.
    #[test]
    fn multisampled_drawable_resolves_at_present() {
        vmmate_gpulock::gpu_test_guard!();
        unsafe extern "C" {
            fn glBegin(mode: GLenum);
            fn glEnd();
            fn glVertex2f(x: f32, y: f32);
            fn glColor3f(r: f32, g: f32, b: f32);
        }
        const N: i32 = 16;
        // SAFETY: as in the tests above; the context is current for every call.
        unsafe {
            let ctx = vmm_gl_context_create(0, std::ptr::null_mut());
            assert!(!ctx.is_null(), "no CGL context");
            assert_eq!(vmm_gl_make_current(ctx), 1);
            let mut slot = std::ptr::null_mut();
            let fbo = vmm_gl_fb_ensure(&mut slot, N, N, ctx, 1 | (4 << 8));
            assert_ne!(fbo, 0, "a multisampled drawable");
            glBindFramebuffer(GL_FRAMEBUFFER, fbo);
            let mut samples = 0;
            glGetIntegerv(0x80A9, &mut samples); // GL_SAMPLES
            assert!(samples > 1, "GL_SAMPLES {samples}");
            glClearColor(0.0, 0.0, 0.0, 1.0);
            glClear(0x4000);
            glColor3f(1.0, 1.0, 1.0);
            glBegin(0x0004); // GL_TRIANGLES: the lower-left half, a diagonal edge
            glVertex2f(-1.0, -1.0);
            glVertex2f(1.0, -1.0);
            glVertex2f(-1.0, 1.0);
            glEnd();
            assert_eq!(glGetError(), 0);
            let px = {
                let mut f = fb_of(slot);
                let i = f.current_index();
                f.read_bgra(i).to_vec()
            };
            let at = |x: i32, y: i32| px[((y * N + x) * 4) as usize];
            assert_eq!(at(1, 1), 255, "inside");
            assert_eq!(at(N - 2, N - 2), 0, "outside");
            let partial = (0..N)
                .filter(|&x| (1..255).contains(&at(x, N - 1 - x)))
                .count();
            assert!(
                partial > N as usize / 2,
                "edge pixels partly covered: {partial} of {N}"
            );
            // glReadPixels of framebuffer 0 (the drawable's) through the layer's wrapper
            glBindFramebuffer(GL_FRAMEBUFFER, fbo);
            let mut one = [0u8; 4];
            read_pixels(
                1,
                1,
                1,
                1,
                GL_BGRA,
                GL_UNSIGNED_INT_8_8_8_8_REV,
                one.as_mut_ptr().cast(),
            );
            assert_eq!(glGetError(), 0, "read of a multisampled framebuffer 0");
            assert_eq!(one, [255, 255, 255, 255]);
            // the other reads of framebuffer 0 through their wrappers (resolved): a copy into
            // a texture, a sub-copy, a scaled blit, a zoomed glCopyPixels
            unsafe extern "C" {
                fn glGenTextures(n: i32, t: *mut GLuint);
                fn glBindTexture(target: GLenum, t: GLuint);
                fn glDeleteTextures(n: i32, t: *const GLuint);
                fn glPixelZoom(x: f32, y: f32);
                fn glRasterPos2i(x: i32, y: i32);
                fn glMatrixMode(m: GLenum);
                fn glLoadIdentity();
                fn glOrtho(l: f64, r: f64, b: f64, t: f64, n: f64, f: f64);
            }
            const TEX2D: GLenum = 0x0DE1;
            let mut tex = 0;
            glGenTextures(1, &mut tex);
            glBindTexture(TEX2D, tex);
            copy_tex_image_2d(TEX2D, 0, GL_RGBA8, 0, 0, 4, 4, 0);
            assert_eq!(
                glGetError(),
                0,
                "glCopyTexImage2D of a multisampled framebuffer 0"
            );
            let mut texel = [0u8; 64];
            glGetTexImage(
                TEX2D,
                0,
                GL_BGRA,
                GL_UNSIGNED_INT_8_8_8_8_REV,
                texel.as_mut_ptr().cast(),
            );
            assert_eq!(&texel[20..24], &[255, 255, 255, 255], "texel (1, 1) white");
            copy_tex_sub_image_2d(TEX2D, 0, 0, 0, N - 4, N - 4, 4, 4);
            assert_eq!(glGetError(), 0, "glCopyTexSubImage2D");
            glGetTexImage(
                TEX2D,
                0,
                GL_BGRA,
                GL_UNSIGNED_INT_8_8_8_8_REV,
                texel.as_mut_ptr().cast(),
            );
            assert_eq!(&texel[..4], &[0, 0, 0, 255], "outside corner black");
            glDeleteTextures(1, &tex);
            // a scaled blit into a single-sample framebuffer
            let (mut dst, mut rb) = (0, 0);
            glGenRenderbuffers(1, &mut rb);
            glBindRenderbuffer(GL_RENDERBUFFER, rb);
            glRenderbufferStorage(GL_RENDERBUFFER, GL_RGBA8, N / 2, N / 2);
            glGenFramebuffers(1, &mut dst);
            glBindFramebuffer(GL_DRAW_FRAMEBUFFER, dst);
            glFramebufferRenderbuffer(
                GL_DRAW_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_RENDERBUFFER,
                rb,
            );
            glBindFramebuffer(GL_READ_FRAMEBUFFER, fbo);
            blit_framebuffer(0, 0, N, N, 0, 0, N / 2, N / 2, 0x4000, 0x2601);
            assert_eq!(
                glGetError(),
                0,
                "scaled glBlitFramebuffer from a multisampled framebuffer 0"
            );
            glBindFramebuffer(GL_READ_FRAMEBUFFER, dst);
            let mut half = [0u8; 4];
            glReadPixels(
                0,
                0,
                1,
                1,
                GL_BGRA,
                GL_UNSIGNED_INT_8_8_8_8_REV,
                half.as_mut_ptr().cast(),
            );
            assert_eq!(
                half,
                [255, 255, 255, 255],
                "the blit read the resolved image"
            );
            glBindFramebuffer(GL_FRAMEBUFFER, fbo);
            glDeleteFramebuffers(1, &dst);
            glDeleteRenderbuffers(1, &rb);
            // glCopyPixels with a zoom (Apple's legacy path, from the resolved image)
            glMatrixMode(0x1701);
            glLoadIdentity();
            glOrtho(0.0, N as f64, 0.0, N as f64, -1.0, 1.0);
            glMatrixMode(0x1700);
            glLoadIdentity();
            glRasterPos2i(N / 2, N / 2);
            glPixelZoom(2.0, 2.0);
            copy_pixels(0, 0, 2, 2, 0x1800);
            assert_eq!(
                glGetError(),
                0,
                "zoomed glCopyPixels of a multisampled framebuffer 0"
            );
            glPixelZoom(1.0, 1.0);
            glBindFramebuffer(GL_FRAMEBUFFER, 0);
            vmm_gl_fb_free(slot, 1);
            assert_eq!(vmm_gl_make_current(std::ptr::null_mut()), 1);
            vmm_gl_context_destroy(ctx);
        }
    }

    /// A drawable that grows past its surfaces' row length (a 640 x 480 window made
    /// 1920 x 1080 by a display-mode change, ddraw's tests) is re-bound in every context it
    /// was current in, the resizing one and another of its share group: each texture is made
    /// over the new surface at the new size (Metal asserted "IOSurface texture: bytesPerRow
    /// (2560) must be greater or equal to (7680)" when a texture name bound to the old
    /// surface was re-specified at the new size), and what is drawn reads back.
    #[test]
    fn growing_drawable_rebinds_over_the_new_surfaces() {
        vmmate_gpulock::gpu_test_guard!();
        // SAFETY: as in the tests above; every context is made current before use.
        unsafe {
            let a = vmm_gl_context_create(1, std::ptr::null_mut());
            let b = vmm_gl_context_create(1, a);
            assert!(!a.is_null() && !b.is_null());
            assert_eq!(vmm_gl_make_current(a), 1);
            let mut slot = std::ptr::null_mut();
            assert_ne!(vmm_gl_fb_ensure(&mut slot, 640, 480, a, 1), 0);
            // the app's draws leave the drawable's framebuffer bound (opengl32 maps
            // framebuffer 0 to it) when the drawable is resized
            for (w, h) in [(111, 1), (1920, 1080), (640, 480), (1920, 1080), (640, 480)] {
                for ctx in [a, b] {
                    assert_eq!(vmm_gl_make_current(ctx), 1);
                    let fbo = vmm_gl_fb_ensure(&mut slot, w, h, ctx, 1);
                    assert_ne!(fbo, 0, "{w}x{h}");
                    glBindFramebuffer(GL_FRAMEBUFFER, fbo);
                    glClearColor(0.0, 1.0, 0.0, 1.0);
                    glClear(0x4000);
                    assert_eq!(glGetError(), 0);
                    let mut f = fb_of(slot);
                    let i = f.current_index();
                    let px = f.read_bgra(i);
                    assert_eq!(px.len(), w as usize * h as usize * 4);
                    let last = px.len() - 4;
                    assert_eq!(&px[last..], &[0, 255, 0, 255], "{w}x{h}: top-right pixel");
                }
            }
            assert_eq!(vmm_gl_make_current(a), 1);
            vmm_gl_fb_free(slot, 1);
            assert_eq!(vmm_gl_make_current(std::ptr::null_mut()), 1);
            vmm_gl_context_destroy(b);
            vmm_gl_context_destroy(a);
        }
    }

    /// What OpenGL may bind over a colour surface (no GPU): the texture within the
    /// surface's size, 4-byte elements, rows and allocation.
    #[test]
    fn bgra_fits_bounds() {
        let sz = (640, 480);
        assert!(bgra_fits((640, 480), sz, 4, 2560, 2560 * 480));
        assert!(
            !bgra_fits((1920, 1080), sz, 4, 2560, 2560 * 480),
            "ddraw's case"
        );
        assert!(
            !bgra_fits((641, 480), sz, 4, 2560 * 2, usize::MAX),
            "wider than the surface"
        );
        assert!(
            !bgra_fits((640, 481), sz, 4, 2560, usize::MAX),
            "taller than the surface"
        );
        assert!(
            !bgra_fits((640, 480), sz, 4, 2556, usize::MAX),
            "row too short"
        );
        assert!(
            !bgra_fits((640, 480), sz, 4, 2560, 2560 * 480 - 1),
            "past the allocation"
        );
        assert!(
            !bgra_fits((640, 480), sz, 2, 2560, usize::MAX),
            "2-byte elements"
        );
        assert!(!bgra_fits((0, 480), sz, 4, 2560, usize::MAX));
        assert!(!bgra_fits((-1, 480), sz, 4, 2560, usize::MAX));
        assert!(
            !bgra_fits((1, 2), (1, 2), 4, usize::MAX, usize::MAX),
            "row x height overflows"
        );
    }

    /// ddraw's sequence (2026-10-19): a context made current on a drawable at 1920 x 1080
    /// (the fullscreen window) draws there, and the drawable shrinks to 640 x 480 before
    /// that work was waited for (the flush before ddraw's next glClear re-binds it). Re-binding
    /// the same texture names to the new surfaces made Apple's OpenGL build a 1920-wide Metal
    /// texture over the new surface's 2560-byte rows: Metal's validation aborted the process
    /// ("IOSurface texture: bytesPerRow (2560) must be greater or equal to (7680)"; this test
    /// aborted the same way before the fix). With fresh names the clear lands in the new
    /// buffer.
    #[test]
    fn shrinking_drawable_with_work_in_flight() {
        vmmate_gpulock::gpu_test_guard!();
        // SAFETY: as in the tests above.
        unsafe {
            let ctx = vmm_gl_context_create(1, std::ptr::null_mut());
            assert!(!ctx.is_null());
            assert_eq!(vmm_gl_make_current(ctx), 1);
            let mut slot = std::ptr::null_mut();
            let big = vmm_gl_fb_ensure(&mut slot, 1920, 1080, ctx, 1);
            assert_ne!(big, 0);
            glBindFramebuffer(GL_FRAMEBUFFER, big);
            // drawn at the big size, nothing waited for
            glClearColor(1.0, 0.0, 0.0, 1.0);
            glClear(0x4000);
            let fbo = vmm_gl_fb_ensure(&mut slot, 640, 480, ctx, 1);
            assert_ne!(fbo, 0);
            glBindFramebuffer(GL_FRAMEBUFFER, fbo);
            glClearColor(0.0, 1.0, 0.0, 1.0);
            glClear(0x4000);
            glBindFramebuffer(GL_FRAMEBUFFER, 0);
            assert_eq!(glGetError(), 0);
            {
                let mut f = fb_of(slot);
                let i = f.current_index();
                let px = f.read_bgra(i);
                assert_eq!(px.len(), 640 * 480 * 4);
                assert_eq!(&px[px.len() - 4..], &[0, 255, 0, 255]);
            }
            vmm_gl_fb_free(slot, 1);
            assert_eq!(vmm_gl_make_current(std::ptr::null_mut()), 1);
            vmm_gl_context_destroy(ctx);
        }
    }

    /// The first framebuffer ensured in a context sizes its viewport; glDrawPixels (absent
    /// from core) lands at window (0, 0) of the draw framebuffer, framebuffer 0 meaning the
    /// drawable's; glCopyPixels copies within it.
    #[test]
    fn draw_and_copy_pixels_over_core() {
        vmmate_gpulock::gpu_test_guard!();
        // SAFETY: as in the test above.
        unsafe {
            let ctx = vmm_gl_context_create(1, std::ptr::null_mut());
            assert!(!ctx.is_null());
            assert_eq!(vmm_gl_make_current(ctx), 1);
            let mut slot = std::ptr::null_mut();
            let fbo = vmm_gl_fb_ensure(&mut slot, 4, 2, ctx, 0);
            assert_ne!(fbo, 0);
            let mut vp = [0; 4];
            glGetIntegerv(0x0BA2, vp.as_mut_ptr());
            assert_eq!(vp, [0, 0, 4, 2], "viewport sized by the first drawable");
            glBindFramebuffer(GL_FRAMEBUFFER, fbo);
            glClearColor(0.0, 0.0, 0.0, 1.0);
            glClear(0x4000);
            // framebuffer 0 bound: the drawable's is used
            glBindFramebuffer(GL_FRAMEBUFFER, 0);
            let px: [u8; 8] = [10, 20, 30, 255, 40, 50, 60, 255]; // BGRA
            draw_pixels(2, 1, GL_BGRA, 0x1401, px.as_ptr().cast());
            assert_eq!(glGetError(), 0);
            let got = fb_of(slot).read_bgra(0).to_vec();
            assert_eq!(&got[..8], &px, "bottom row starts with the two pixels");
            assert_eq!(&got[8..12], &[0, 0, 0, 255]);
            // the second pixel copied to the raster position (0, 0)
            copy_pixels(1, 0, 1, 1, 0x1800);
            assert_eq!(glGetError(), 0);
            let got = fb_of(slot).read_bgra(0).to_vec();
            assert_eq!(&got[..4], &px[4..8]);
            vmm_gl_fb_free(slot, 1);
            assert_eq!(vmm_gl_make_current(std::ptr::null_mut()), 1);
            vmm_gl_context_destroy(ctx);
        }
    }

    /// A context of the same share group reuses a drawable's renderbuffers (what was drawn
    /// stays), and a pbuffer binds as a texture there.
    #[test]
    fn shared_contexts_keep_the_drawable_and_bind_it_as_a_texture() {
        vmmate_gpulock::gpu_test_guard!();
        // SAFETY: as above; every context is made current before use.
        unsafe {
            let a = vmm_gl_context_create(1, std::ptr::null_mut());
            let b = vmm_gl_context_create(1, a);
            let c = vmm_gl_context_create(1, std::ptr::null_mut());
            assert!(!a.is_null() && !b.is_null() && !c.is_null());
            assert_eq!(vmm_gl_make_current(a), 1);
            let mut slot = std::ptr::null_mut();
            let fa = vmm_gl_fb_ensure(&mut slot, 2, 2, a, 0);
            glBindFramebuffer(GL_FRAMEBUFFER, fa);
            glClearColor(1.0, 0.0, 0.0, 1.0);
            glClear(0x4000);
            glBindFramebuffer(GL_FRAMEBUFFER, 0);
            assert_eq!(vmm_gl_make_current(b), 1);
            let fb_b = vmm_gl_fb_ensure(&mut slot, 2, 2, b, 0);
            assert_ne!(fb_b, 0);
            assert_eq!(
                &fb_of(slot).read_bgra(0)[..4],
                &[0, 0, 255, 255],
                "red kept in context b"
            );
            // back in a: its own framebuffer object again (made once per context)
            assert_eq!(vmm_gl_make_current(a), 1);
            assert_eq!(vmm_gl_fb_ensure(&mut slot, 2, 2, a, 0), fa);
            // resized in a: b's framebuffer object is re-attached when b comes back
            assert_eq!(vmm_gl_fb_ensure(&mut slot, 3, 3, a, 0), fa);
            glBindFramebuffer(GL_FRAMEBUFFER, fa);
            glClearColor(0.0, 1.0, 0.0, 1.0);
            glClear(0x4000);
            glBindFramebuffer(GL_FRAMEBUFFER, 0);
            assert_eq!(vmm_gl_make_current(b), 1);
            assert_eq!(vmm_gl_fb_ensure(&mut slot, 3, 3, b, 0), fb_b);
            assert_eq!(fb_of(slot).fbos.len(), 2);
            assert_eq!(
                &fb_of(slot).read_bgra(0)[..4],
                &[0, 255, 0, 255],
                "the resized green in b"
            );
            assert_eq!(glGetError(), 0);
            let mut tex = 0;
            glGenTextures(1, &mut tex);
            glBindTexture(0x0DE1, tex);
            assert_eq!(vmm_gl_fb_copy_to_texture(slot, 0x0DE1, 0x8058, 0), 1);
            // 3 x 3 BGRA (pack alignment 4: rows of 12 bytes)
            let mut out = [0u8; 36];
            glGetTexImage(
                0x0DE1,
                0,
                GL_BGRA,
                GL_UNSIGNED_INT_8_8_8_8_REV,
                out.as_mut_ptr().cast(),
            );
            assert_eq!(
                &out[..4],
                &[0, 255, 0, 255],
                "the pbuffer's green as a texture"
            );
            glDeleteTextures(1, &tex);
            // another share group sees the drawable too (IOSurface colour buffers): its
            // contents as a texture there, and read back through its own framebuffer object
            assert_eq!(vmm_gl_make_current(c), 1);
            let mut tex2 = 0;
            glGenTextures(1, &mut tex2);
            glBindTexture(0x0DE1, tex2);
            assert_eq!(vmm_gl_fb_copy_to_texture(slot, 0x0DE1, 0x8058, 0), 1);
            let mut out2 = [0u8; 36];
            glGetTexImage(
                0x0DE1,
                0,
                GL_BGRA,
                GL_UNSIGNED_INT_8_8_8_8_REV,
                out2.as_mut_ptr().cast(),
            );
            assert_eq!(
                &out2[..4],
                &[0, 255, 0, 255],
                "green in an unshared context"
            );
            glDeleteTextures(1, &tex2);
            let fb_c = vmm_gl_fb_ensure(&mut slot, 3, 3, c, 0);
            assert_ne!(fb_c, 0);
            assert_eq!(&fb_of(slot).read_bgra(0)[..4], &[0, 255, 0, 255]);
            // drawn in c, seen in a
            glBindFramebuffer(GL_FRAMEBUFFER, fb_c);
            glClearColor(0.0, 0.0, 1.0, 1.0);
            glClear(0x4000);
            glBindFramebuffer(GL_FRAMEBUFFER, 0);
            assert_eq!(vmm_gl_make_current(a), 1);
            assert_eq!(vmm_gl_fb_ensure(&mut slot, 3, 3, a, 0), fa);
            assert_eq!(
                &fb_of(slot).read_bgra(0)[..4],
                &[255, 0, 0, 255],
                "blue from c, seen in a"
            );
            assert_eq!(glGetError(), 0);
            assert_eq!(vmm_gl_make_current(b), 1);
            vmm_gl_fb_free(slot, 1);
            // freed in b: a's and c's framebuffer objects go when they are next current (they
            // would keep the textures and IOSurfaces alive), what is queued goes with them
            let ((ga, ia), (_, ic)) = (ids_of(a), ids_of(c));
            assert!(ctx_pending().lock().unwrap().contains_key(&ia));
            assert_eq!(vmm_gl_make_current(a), 1);
            assert_eq!(glIsFramebuffer(fa), 0, "a's object deleted at make-current");
            assert!(!ctx_pending().lock().unwrap().contains_key(&ia));
            assert!(ctx_pending().lock().unwrap().contains_key(&ic));
            assert_eq!(vmm_gl_make_current(std::ptr::null_mut()), 1);
            vmm_gl_context_destroy(c);
            assert!(
                !ctx_pending().lock().unwrap().contains_key(&ic),
                "dropped with c"
            );
            for ctx in [b, a] {
                vmm_gl_context_destroy(ctx);
            }
            assert!(
                !pending().lock().unwrap().contains_key(&ga),
                "dropped with the group"
            );
            delete_in_group(ga, &[1], &[1]);
            assert!(
                !pending().lock().unwrap().contains_key(&ga),
                "not queued for a gone group"
            );
        }
    }

    /// One context made current on a second drawable (two memory DCs): a binding of the
    /// first drawable's framebuffer moves to the second, so win32u's glDrawPixels at
    /// make-current fills the second, not the first.
    #[test]
    fn one_context_two_drawables_moves_framebuffer_zero() {
        vmmate_gpulock::gpu_test_guard!();
        // SAFETY: as above.
        unsafe {
            let ctx = vmm_gl_context_create(1, std::ptr::null_mut());
            assert_eq!(vmm_gl_make_current(ctx), 1);
            let (mut sa, mut sb) = (std::ptr::null_mut(), std::ptr::null_mut());
            let fa = vmm_gl_fb_ensure(&mut sa, 2, 1, ctx, 0);
            glBindFramebuffer(GL_FRAMEBUFFER, fa); // what opengl32 binds for framebuffer 0
            glClearColor(0.0, 0.0, 0.0, 1.0);
            glClear(0x4000);
            let fb = vmm_gl_fb_ensure(&mut sb, 2, 1, ctx, 0);
            assert_ne!(fb, fa);
            let mut bound = 0;
            glGetIntegerv(GL_FRAMEBUFFER_BINDING, &mut bound);
            assert_eq!(bound as GLuint, fb, "the binding followed the drawable");
            glClear(0x4000);
            let px: [u8; 8] = [1, 2, 3, 255, 4, 5, 6, 255];
            draw_pixels(2, 1, GL_BGRA, 0x1401, px.as_ptr().cast());
            assert_eq!(glGetError(), 0);
            assert_eq!(&fb_of(sb).read_bgra(0)[..8], &px);
            assert_eq!(&fb_of(sa).read_bgra(0)[..4], &[0, 0, 0, 255]);
            glBindFramebuffer(GL_FRAMEBUFFER, 0);
            vmm_gl_fb_free(sa, 1);
            vmm_gl_fb_free(sb, 1);
            assert_eq!(vmm_gl_make_current(std::ptr::null_mut()), 1);
            vmm_gl_context_destroy(ctx);
        }
    }

    /// With no current context, binding a pbuffer as a texture fails instead of calling GL.
    #[test]
    fn copy_to_texture_without_a_context_fails() {
        vmmate_gpulock::gpu_test_guard!();
        // SAFETY: as above.
        unsafe {
            let ctx = vmm_gl_context_create(1, std::ptr::null_mut());
            assert_eq!(vmm_gl_make_current(ctx), 1);
            let mut slot = std::ptr::null_mut();
            assert_ne!(vmm_gl_fb_ensure(&mut slot, 2, 2, ctx, 0), 0);
            assert_eq!(vmm_gl_make_current(std::ptr::null_mut()), 1);
            assert_eq!(vmm_gl_fb_copy_to_texture(slot, 0x0DE1, 0x8058, 0), 0);
            assert_eq!(vmm_gl_make_current(ctx), 1);
            vmm_gl_fb_free(slot, 1);
            assert_eq!(vmm_gl_make_current(std::ptr::null_mut()), 1);
            vmm_gl_context_destroy(ctx);
        }
    }

    /// win32u's memory-DC sequence after SelectObject: the old drawable is freed (its
    /// framebuffer deleted while bound), a new one ensured (names reused), the new bitmap
    /// written with glDrawPixels, then read back.
    #[test]
    fn memory_dc_bitmap_switch() {
        vmmate_gpulock::gpu_test_guard!();
        // SAFETY: as above.
        unsafe {
            let ctx = vmm_gl_context_create(2, std::ptr::null_mut());
            assert_eq!(vmm_gl_make_current(ctx), 1);
            let (mut sa, mut sb) = (std::ptr::null_mut(), std::ptr::null_mut());
            let fa = vmm_gl_fb_ensure(&mut sa, 4, 4, ctx, 0);
            glBindFramebuffer(GL_FRAMEBUFFER, fa);
            glClearColor(0.5, 0.0, 0.0, 1.0);
            glClear(0x4000);
            vmm_gl_fb_free(sa, 0);
            let mut bound = [0; 2];
            glGetIntegerv(GL_FRAMEBUFFER_BINDING, &mut bound[0]);
            glGetIntegerv(GL_READ_FRAMEBUFFER_BINDING, &mut bound[1]);
            eprintln!("after free: bound {bound:?}");
            let fb = vmm_gl_fb_ensure(&mut sb, 12, 12, ctx, 0);
            eprintln!("B fbo {fb} (A was {fa})");
            let px = vec![0xdcu8; 12 * 6 * 4];
            draw_pixels(12, 6, GL_BGRA, 0x1401, px.as_ptr().cast());
            eprintln!("err {}", glGetError());
            let got = fb_of(sb).read_bgra(0).to_vec();
            assert_eq!(&got[..4], &[0xdc; 4]);
            glBindFramebuffer(GL_FRAMEBUFFER, fb);
            let mut p = [0u8; 4];
            glReadPixels(0, 0, 1, 1, GL_BGRA, 0x1401, p.as_mut_ptr().cast());
            assert_eq!(p, [0xdc; 4], "read through the bound framebuffer");
            glBindFramebuffer(GL_FRAMEBUFFER, 0);
            vmm_gl_fb_free(sb, 1);
            assert_eq!(vmm_gl_make_current(std::ptr::null_mut()), 1);
            vmm_gl_context_destroy(ctx);
        }
    }
}
