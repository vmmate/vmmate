//! OpenGL depth-texture feedback barrier on Apple's tile-based GPU (`VMMATE_GL_FEEDBACK`).
//!
//! Deferred renderers (SuperTuxKart) bind an FBO whose depth attachment is texture `D`, sample
//! `D` in a full-screen pass (depth writes off), then in the same FBO draw sprites that write
//! depth, then draw soft particles that sample `D` again. Apple's OpenGL-on-Metal driver keeps
//! all three in one tile render pass, so samples of `D` can read corrupt values in the 8x4
//! tiles written by later draws.
//!
//! This module tracks texture bindings, the draw FBO's depth texture `D`, and read/write
//! transitions on `D` within a render pass, inserting `glTextureBarrierNV()` (or `glFlush()`
//! when the extension is absent) at both read->write and write->read transitions. It wraps
//! entry points outside `glcompat` in [`super::vmm_gl_get_proc_address`], so it applies to
//! core, compatibility, and legacy contexts alike.

use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::{CStr, c_void};
use std::io::Write;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

use super::{
    GLboolean, GLenum, GLint, GLsizei, GLuint, glGetIntegerv, glGetProgramiv, glGetString,
    glGetStringi,
};

#[link(name = "OpenGL", kind = "framework")]
unsafe extern "C" {
    fn glIsEnabled(cap: GLenum) -> GLboolean;
    fn glGetBooleanv(pname: GLenum, out: *mut GLboolean);
    fn glGetFramebufferAttachmentParameteriv(
        target: GLenum,
        attachment: GLenum,
        pname: GLenum,
        out: *mut GLint,
    );
    fn glGetActiveUniform(
        program: GLuint,
        index: GLuint,
        buf_size: GLsizei,
        length: *mut GLsizei,
        size: *mut GLint,
        ty: *mut GLenum,
        name: *mut u8,
    );
    fn glGetUniformLocation(program: GLuint, name: *const u8) -> GLint;
    fn glGetUniformiv(program: GLuint, location: GLint, out: *mut GLint);
    fn glFlush();
}

const UNITS: usize = 192;
const TARGETS: usize = 7;

const GL_DEPTH_TEST: GLenum = 0x0B71;
const GL_DEPTH_WRITEMASK: GLenum = 0x0B72;
const GL_TEXTURE: GLenum = 0x1702;
const GL_VERSION: GLenum = 0x1F02;
const GL_EXTENSIONS: GLenum = 0x1F03;
const GL_NUM_EXTENSIONS: GLenum = 0x821D;
const GL_TEXTURE0: GLenum = 0x84C0;
const GL_LINK_STATUS: GLenum = 0x8B82;
const GL_ACTIVE_UNIFORMS: GLenum = 0x8B86;
const GL_ACTIVE_UNIFORM_MAX_LENGTH: GLenum = 0x8B87;
const GL_CURRENT_PROGRAM: GLenum = 0x8B8D;
const GL_DRAW_FRAMEBUFFER_BINDING: GLenum = 0x8CA6;
const GL_DRAW_FRAMEBUFFER: GLenum = 0x8CA9;
const GL_FRAMEBUFFER_ATTACHMENT_OBJECT_TYPE: GLenum = 0x8CD0;
const GL_FRAMEBUFFER_ATTACHMENT_OBJECT_NAME: GLenum = 0x8CD1;
const GL_DEPTH_ATTACHMENT: GLenum = 0x8D00;
const GL_FRAMEBUFFER: GLenum = 0x8D40;

fn target_slot(target: GLenum) -> Option<usize> {
    match target {
        0x0DE1 => Some(0), // GL_TEXTURE_2D
        0x84F5 => Some(1), // GL_TEXTURE_RECTANGLE
        0x8513 => Some(2), // GL_TEXTURE_CUBE_MAP
        0x8C1A => Some(3), // GL_TEXTURE_2D_ARRAY
        0x9009 => Some(4), // GL_TEXTURE_CUBE_MAP_ARRAY
        0x9100 => Some(5), // GL_TEXTURE_2D_MULTISAMPLE
        0x9102 => Some(6), // GL_TEXTURE_2D_MULTISAMPLE_ARRAY
        _ => None,
    }
}

/// Whether uniform type `ty` is a sampler that can read one of the tracked depth-attachment
/// texture targets (including shadow, signed integer, and unsigned integer samplers).
fn is_tracked_sampler(ty: GLenum) -> bool {
    matches!(
        ty,
        0x8B5E // GL_SAMPLER_2D
        | 0x8B60 // GL_SAMPLER_CUBE
        | 0x8B62 // GL_SAMPLER_2D_SHADOW
        | 0x8B63 // GL_SAMPLER_2D_RECT
        | 0x8B64 // GL_SAMPLER_2D_RECT_SHADOW
        | 0x8DC1 // GL_SAMPLER_2D_ARRAY
        | 0x8DC4 // GL_SAMPLER_2D_ARRAY_SHADOW
        | 0x8DC5 // GL_SAMPLER_CUBE_SHADOW
        | 0x8DCA // GL_INT_SAMPLER_2D
        | 0x8DCC // GL_INT_SAMPLER_CUBE
        | 0x8DCD // GL_INT_SAMPLER_2D_RECT
        | 0x8DCF // GL_INT_SAMPLER_2D_ARRAY
        | 0x8DD2 // GL_UNSIGNED_INT_SAMPLER_2D
        | 0x8DD4 // GL_UNSIGNED_INT_SAMPLER_CUBE
        | 0x8DD5 // GL_UNSIGNED_INT_SAMPLER_2D_RECT
        | 0x8DD7 // GL_UNSIGNED_INT_SAMPLER_2D_ARRAY
        | 0x900C // GL_SAMPLER_CUBE_MAP_ARRAY
        | 0x900D // GL_SAMPLER_CUBE_MAP_ARRAY_SHADOW
        | 0x900E // GL_INT_SAMPLER_CUBE_MAP_ARRAY
        | 0x900F // GL_UNSIGNED_INT_SAMPLER_CUBE_MAP_ARRAY
        | 0x9108 // GL_SAMPLER_2D_MULTISAMPLE
        | 0x9109 // GL_INT_SAMPLER_2D_MULTISAMPLE
        | 0x910A // GL_UNSIGNED_INT_SAMPLER_2D_MULTISAMPLE
        | 0x910B // GL_SAMPLER_2D_MULTISAMPLE_ARRAY
        | 0x910C // GL_INT_SAMPLER_2D_MULTISAMPLE_ARRAY
        | 0x910D // GL_UNSIGNED_INT_SAMPLER_2D_MULTISAMPLE_ARRAY
    )
}

/// Whether `VMMATE_GL_FEEDBACK` is enabled (cached once per process; default on, `=0` off).
pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| vmmate_switches::GL_FEEDBACK.on())
}

/// Bumped when any context links, loads or deletes a program: programs are shared between
/// contexts, so a loader thread's relink (or a reused name) outdates every context's cache.
static PROGRAM_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Per-context depth-texture feedback tracker. Lives in [`crate::gl::GlContext`] and is
/// touched only by the thread the context is current on.
pub(crate) struct Feedback {
    active_unit: usize,
    bound: [[GLuint; TARGETS]; UNITS],
    draw_fbo: GLuint,
    depth_tex: GLuint,
    depth_dirty: bool,
    d_units: u32,
    last_draw_fbo: GLuint,
    read: bool,
    wrote: bool,
    prev: Option<(bool, bool)>,
    programs: HashMap<GLuint, Option<Vec<GLint>>>,
    programs_epoch: u64,
    barriers: u64,
    barrier_fn: Option<extern "C" fn()>,
}

impl Feedback {
    pub(crate) fn new() -> Box<Self> {
        Box::new(Self {
            active_unit: 0,
            bound: [[0; TARGETS]; UNITS],
            draw_fbo: 0,
            depth_tex: 0,
            depth_dirty: false,
            d_units: 0,
            last_draw_fbo: 0,
            read: false,
            wrote: false,
            prev: None,
            programs: HashMap::new(),
            programs_epoch: 0,
            barriers: 0,
            barrier_fn: None,
        })
    }

    /// Make `fb` (null: none) this thread's current feedback tracker; forced null when
    /// `VMMATE_GL_FEEDBACK=0`.
    ///
    /// # Safety
    /// `fb` is null or belongs to the context just made current on this thread.
    pub(crate) unsafe fn set_current(fb: *mut Self) {
        let p = if enabled() { fb } else { std::ptr::null_mut() };
        CURRENT.with(|c| c.set(p));
    }

    /// Forget `fb` if it is this thread's current tracker (its context is being destroyed).
    pub(crate) fn forget(fb: *mut Self) {
        CURRENT.with(|c| {
            if c.get() == fb {
                c.set(std::ptr::null_mut());
            }
        });
    }

    /// Update the active texture unit (`glActiveTexture`).
    pub(super) fn on_active_texture(&mut self, unit: GLenum) {
        if let Some(idx) = unit.checked_sub(GL_TEXTURE0) {
            self.active_unit = idx as usize;
        }
    }

    /// Track a texture binding on the current active unit (`glBindTexture`).
    pub(super) fn on_bind_texture(&mut self, target: GLenum, texture: GLuint) {
        let Some(slot) = target_slot(target) else {
            return;
        };
        if self.active_unit >= UNITS {
            return;
        }
        let prev = self.bound[self.active_unit][slot];
        if prev == texture {
            return;
        }
        self.bound[self.active_unit][slot] = texture;
        if self.depth_tex != 0 {
            if prev == self.depth_tex {
                self.d_units = self.d_units.saturating_sub(1);
            }
            if texture == self.depth_tex {
                self.d_units = self.d_units.saturating_add(1);
            }
        }
    }

    fn delete_textures_where(&mut self, mut matches: impl FnMut(GLuint) -> bool) {
        for slot in self.bound.iter_mut().flatten() {
            if *slot != 0 && matches(*slot) {
                if self.depth_tex != 0 && *slot == self.depth_tex {
                    self.d_units = self.d_units.saturating_sub(1);
                }
                *slot = 0;
            }
        }
        self.depth_dirty = true;
    }

    /// Clear bindings of deleted textures and mark depth attachment dirty (`glDeleteTextures`).
    fn on_delete_textures_raw(&mut self, n: GLsizei, ids: *const GLuint) {
        if ids.is_null() || n <= 0 {
            return;
        }
        let count = n as usize;
        self.delete_textures_where(|tex| {
            // SAFETY: GL already accepted `ids` for `count` names; unaligned reads allowed.
            (0..count).any(|i| unsafe { ids.add(i).read_unaligned() } == tex)
        });
    }

    /// Track draw framebuffer binding (`glBindFramebuffer`).
    pub(super) fn on_bind_framebuffer(&mut self, target: GLenum, fb: GLuint) {
        if target == GL_FRAMEBUFFER || target == GL_DRAW_FRAMEBUFFER {
            self.draw_fbo = fb;
            self.depth_dirty = true;
        }
    }

    fn delete_framebuffers_where(&mut self, mut matches: impl FnMut(GLuint) -> bool) {
        if self.draw_fbo != 0 && matches(self.draw_fbo) {
            self.draw_fbo = 0;
            self.depth_tex = 0;
            self.d_units = 0;
            self.depth_dirty = false;
        }
        if self.last_draw_fbo != 0 && matches(self.last_draw_fbo) {
            self.last_draw_fbo = 0;
            self.read = false;
            self.wrote = false;
            self.prev = None;
        }
    }

    /// Reset current draw FBO if deleted (`glDeleteFramebuffers`).
    fn on_delete_framebuffers_raw(&mut self, n: GLsizei, ids: *const GLuint) {
        if ids.is_null() || n <= 0 {
            return;
        }
        let count = n as usize;
        self.delete_framebuffers_where(|fb| {
            // SAFETY: GL already accepted `ids` for `count` names; unaligned reads allowed.
            (0..count).any(|i| unsafe { ids.add(i).read_unaligned() } == fb)
        });
    }

    /// Mark depth attachment dirty after an FBO attachment change.
    fn on_framebuffer_attach(&mut self) {
        self.depth_dirty = true;
    }

    /// Set the current draw FBO's depth texture `D` (0 = none) and recount `d_units`.
    pub(super) fn set_depth_tex(&mut self, tex: GLuint) {
        self.depth_tex = tex;
        self.depth_dirty = false;
        self.d_units = if tex == 0 {
            0
        } else {
            self.bound.iter().flatten().filter(|&&t| t == tex).count() as u32
        };
    }

    /// Record a draw that `samples` and/or `writes` the draw FBO's depth texture `D`, returning
    /// whether a barrier is needed BEFORE this draw.
    pub(super) fn on_draw(&mut self, samples: bool, writes: bool) -> bool {
        if self.draw_fbo != self.last_draw_fbo {
            self.last_draw_fbo = self.draw_fbo;
            self.read = false;
            self.wrote = false;
            self.prev = None;
        }
        if !samples && !writes {
            return false;
        }
        let kind = (samples, writes);
        let barrier = if self.prev == Some(kind) {
            false
        } else if (samples && self.wrote) || (writes && self.read) {
            self.read = false;
            self.wrote = false;
            true
        } else {
            false
        };
        self.read |= samples;
        self.wrote |= writes;
        self.prev = Some(kind);
        if barrier {
            self.barriers = self.barriers.saturating_add(1);
        }
        barrier
    }

    /// Query the draw FBO's depth attachment texture `D` when dirty, without leaving any GL
    /// error behind.
    fn refresh_depth(&mut self) {
        let mut actual_fbo: GLint = 0;
        // SAFETY: context is current; GL_DRAW_FRAMEBUFFER_BINDING takes one GLint.
        unsafe { glGetIntegerv(GL_DRAW_FRAMEBUFFER_BINDING, &mut actual_fbo) };
        if actual_fbo <= 0 {
            self.draw_fbo = 0;
            self.set_depth_tex(0);
            return;
        }
        self.draw_fbo = actual_fbo as GLuint;

        let mut obj_type: GLint = 0;
        // SAFETY: context is current and a non-zero draw FBO is bound; OBJECT_TYPE is valid
        // for GL_DEPTH_ATTACHMENT even when unattached (returns GL_NONE without error).
        unsafe {
            glGetFramebufferAttachmentParameteriv(
                GL_DRAW_FRAMEBUFFER,
                GL_DEPTH_ATTACHMENT,
                GL_FRAMEBUFFER_ATTACHMENT_OBJECT_TYPE,
                &mut obj_type,
            );
        }
        let d = if obj_type as GLenum == GL_TEXTURE {
            let mut name: GLint = 0;
            // SAFETY: context is current, non-zero draw FBO bound, and OBJECT_TYPE == GL_TEXTURE.
            unsafe {
                glGetFramebufferAttachmentParameteriv(
                    GL_DRAW_FRAMEBUFFER,
                    GL_DEPTH_ATTACHMENT,
                    GL_FRAMEBUFFER_ATTACHMENT_OBJECT_NAME,
                    &mut name,
                );
            }
            name.max(0) as GLuint
        } else {
            0
        };
        self.set_depth_tex(d);
    }

    /// Whether the current shader program samples `self.depth_tex` through any active sampler.
    fn program_samples_d(&mut self) -> bool {
        // In a compatibility context with no app program, fixed function may sample any unit.
        if super::current().is_some_and(|c| c.ff.app_program == 0) {
            return true;
        }
        let mut prog: GLint = 0;
        // SAFETY: context is current; GL_CURRENT_PROGRAM takes one GLint.
        unsafe { glGetIntegerv(GL_CURRENT_PROGRAM, &mut prog) };
        if prog <= 0 {
            return true;
        }
        let prog = prog as GLuint;
        // After a failed relink GL keeps running the old executable but refuses uniform queries.
        let epoch = PROGRAM_EPOCH.load(Ordering::Acquire);
        if self.programs_epoch != epoch {
            self.programs.clear();
            self.programs_epoch = epoch;
        }
        let locs = self
            .programs
            .entry(prog)
            .or_insert_with(|| enumerate_samplers(prog));
        let Some(locs) = locs else {
            return true;
        };
        for &loc in locs.iter() {
            let mut unit: GLint = -1;
            // SAFETY: context is current; `prog` is the current linked program and `loc` is a
            // valid active sampler uniform location of `prog`.
            unsafe { glGetUniformiv(prog, loc, &mut unit) };
            if let Ok(u) = usize::try_from(unit)
                && u < UNITS
                && self.bound[u].contains(&self.depth_tex)
            {
                return true;
            }
        }
        false
    }

    fn emit_barrier(&mut self) {
        let f = *self.barrier_fn.get_or_insert_with(detect_barrier);
        f();
    }

    /// Run before every draw call on the current context.
    fn before_draw(&mut self) {
        if self.draw_fbo == 0 {
            return;
        }
        if self.depth_dirty {
            self.refresh_depth();
        }
        if self.depth_tex == 0 {
            return;
        }
        if self.d_units == 0 {
            let pending_read = self.draw_fbo == self.last_draw_fbo && self.read;
            if !pending_read {
                // Fast path: D is not bound on any unit and no read is pending in this pass, so
                // record a write conservatively with zero GL queries.
                let _ = self.on_draw(false, true);
                return;
            }
            let writes = depth_writes_enabled();
            if self.on_draw(false, writes) {
                self.emit_barrier();
            }
            return;
        }
        let writes = depth_writes_enabled();
        let samples = self.program_samples_d();
        if self.on_draw(samples, writes) {
            self.emit_barrier();
        }
    }

    /// `glEnd` hook: in compat mode `glEnd` flushes immediate-mode vertices; in legacy 2.1
    /// OpenGL forbids queries inside `glBegin`..`glEnd`, so only run `before_draw` when the
    /// compat layer owns immediate mode.
    fn before_end(&mut self) {
        if super::current().is_some() {
            self.before_draw();
        }
    }

    #[cfg(test)]
    pub(super) fn on_delete_textures(&mut self, ids: &[GLuint]) {
        self.delete_textures_where(|tex| ids.contains(&tex));
    }

    #[cfg(test)]
    pub(super) fn on_delete_framebuffers(&mut self, ids: &[GLuint]) {
        self.delete_framebuffers_where(|fb| ids.contains(&fb));
    }

    #[cfg(test)]
    pub(super) fn barriers(&self) -> u64 {
        self.barriers
    }

    #[cfg(test)]
    pub(super) fn d_units(&self) -> u32 {
        self.d_units
    }

    #[cfg(test)]
    pub(super) fn depth_dirty(&self) -> bool {
        self.depth_dirty
    }

    #[cfg(test)]
    pub(super) fn draw_fbo(&self) -> GLuint {
        self.draw_fbo
    }
}

/// A program was relinked, loaded or deleted (`PROGRAM_EPOCH`).
fn program_changed() {
    PROGRAM_EPOCH.fetch_add(1, Ordering::AcqRel);
}

fn depth_writes_enabled() -> bool {
    let mut mask: GLboolean = 0;
    // SAFETY: context is current; GL_DEPTH_TEST and GL_DEPTH_WRITEMASK are valid in all profiles.
    unsafe {
        if glIsEnabled(GL_DEPTH_TEST) == 0 {
            return false;
        }
        glGetBooleanv(GL_DEPTH_WRITEMASK, &mut mask);
    }
    mask != 0
}

/// Locations of `prog`'s tracked samplers; `None` when its last link failed.
fn enumerate_samplers(prog: GLuint) -> Option<Vec<GLint>> {
    let (mut linked, mut count, mut max_len): (GLint, GLint, GLint) = (0, 0, 0);
    // SAFETY: context is current; `prog` is the current linked program.
    unsafe {
        glGetProgramiv(prog, GL_LINK_STATUS, &mut linked);
        glGetProgramiv(prog, GL_ACTIVE_UNIFORMS, &mut count);
        glGetProgramiv(prog, GL_ACTIVE_UNIFORM_MAX_LENGTH, &mut max_len);
    }
    if linked == 0 {
        return None;
    }
    if count <= 0 || max_len <= 0 {
        return Some(Vec::new());
    }
    let buf_len = (max_len as usize).clamp(1, 65536);
    let mut buf = vec![0u8; buf_len];
    let mut elem = Vec::new();
    let mut locs = Vec::new();

    for idx in 0..count as GLuint {
        let (mut len, mut size, mut ty): (GLsizei, GLint, GLenum) = (0, 0, 0);
        // SAFETY: context is current; `prog` is linked; `idx < count`; `buf` has `buf_len` bytes.
        unsafe {
            glGetActiveUniform(
                prog,
                idx,
                buf_len as GLsizei,
                &mut len,
                &mut size,
                &mut ty,
                buf.as_mut_ptr(),
            );
        }
        if !is_tracked_sampler(ty) {
            continue;
        }
        let raw_len = (len.max(0) as usize).min(buf_len - 1);
        buf[raw_len] = 0;
        if size <= 1 {
            // SAFETY: context is current; `prog` is linked; `buf` is NUL-terminated.
            let loc = unsafe { glGetUniformLocation(prog, buf.as_ptr()) };
            if loc >= 0 {
                locs.push(loc);
            }
        } else {
            let raw = &buf[..raw_len];
            let base = raw.strip_suffix(b"[0]").unwrap_or(raw);
            let cap = (size as usize).min(4096);
            for i in 0..cap {
                elem.clear();
                elem.extend_from_slice(base);
                let _ = write!(&mut elem, "[{i}]\0");
                // SAFETY: context is current; `prog` is linked; `elem` is NUL-terminated.
                let loc = unsafe { glGetUniformLocation(prog, elem.as_ptr()) };
                if loc >= 0 {
                    locs.push(loc);
                }
            }
        }
    }
    Some(locs)
}

extern "C" fn flush_fallback() {
    // SAFETY: a context is current (only called from `emit_barrier` during a draw).
    unsafe { glFlush() };
}

fn detect_barrier() -> extern "C" fn() {
    // SAFETY: a context is current; GL_VERSION is valid in all OpenGL versions (1.0..4.6),
    // and any non-null C string has at least one readable byte (its first char or NUL).
    let major_ge_3 = unsafe {
        let ver = glGetString(GL_VERSION);
        !ver.is_null() && *ver >= b'3'
    };
    let has_nv = if major_ge_3 {
        let mut n: GLint = 0;
        // SAFETY: context is current and GL >= 3.0, so GL_NUM_EXTENSIONS and glGetStringi are valid.
        unsafe {
            glGetIntegerv(GL_NUM_EXTENSIONS, &mut n);
            (0..n.max(0) as GLuint).any(|i| {
                let s = glGetStringi(GL_EXTENSIONS, i);
                !s.is_null() && CStr::from_ptr(s.cast()).to_bytes() == b"GL_NV_texture_barrier"
            })
        }
    } else {
        // SAFETY: context is current and GL < 3.0, so glGetString(GL_EXTENSIONS) is valid.
        unsafe {
            let s = glGetString(GL_EXTENSIONS);
            !s.is_null()
                && CStr::from_ptr(s.cast())
                    .to_bytes()
                    .split(|&b| b == b' ')
                    .any(|e| e == b"GL_NV_texture_barrier")
        }
    };
    if has_nv {
        // SAFETY: NUL-terminated symbol name; RTLD_DEFAULT searches the linked OpenGL framework.
        let p = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"glTextureBarrierNV".as_ptr()) };
        if !p.is_null() {
            // SAFETY: `glTextureBarrierNV` has signature `extern "C" fn()`.
            return unsafe { call_ptr::<extern "C" fn()>(p) };
        }
    }
    flush_fallback
}

thread_local! {
    static CURRENT: Cell<*mut Feedback> = const { Cell::new(std::ptr::null_mut()) };
}

#[inline]
fn current<'a>() -> Option<&'a mut Feedback> {
    // SAFETY: pointer is set only by `Feedback::set_current` for the context current on this
    // thread and cleared before that context is destroyed.
    CURRENT.with(|c| unsafe { c.get().as_mut() })
}

#[cfg(test)]
pub(super) fn barriers_now() -> u64 {
    current().map_or(0, |f| f.barriers)
}

#[inline]
unsafe fn call_ptr<F: Copy>(p: *mut c_void) -> F {
    const { assert!(size_of::<F>() == size_of::<*mut c_void>()) };
    // SAFETY: caller guarantees `p` is a non-null `extern "C"` function pointer of type `F`.
    unsafe { std::mem::transmute_copy::<*mut c_void, F>(&p) }
}

/// Atomically bind `slot` to `target` if empty; return `wrapper` when `slot` matches `target`,
/// or `target` unwrapped if `slot` already holds a different target (never overwrite).
pub(super) fn bind_slot(
    slot: &AtomicPtr<c_void>,
    wrapper: *mut c_void,
    target: *mut c_void,
) -> *mut c_void {
    if target.is_null() {
        return std::ptr::null_mut();
    }
    if target == wrapper {
        return wrapper;
    }
    match slot.compare_exchange(
        std::ptr::null_mut(),
        target,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => wrapper,
        Err(existing) if existing == target => wrapper,
        Err(_) => target,
    }
}

macro_rules! hooks {
    ($( $when:ident $name:ident ( $($arg:ident : $ty:ty),* ) => |$f:ident| $hook:expr ; )*) => {
        mod wrap_table {
            use super::*;

            $(
                #[allow(non_upper_case_globals, reason = "matches GL entry point name")]
                static $name: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
            )*

            mod fns {
                use super::super::*;
                $(
                    #[allow(
                        non_snake_case,
                        unused_variables,
                        reason = "matches GL entry point name; hook may ignore unused arguments"
                    )]
                    pub(super) extern "C" fn $name($($arg: $ty),*) {
                        let p = super::$name.load(Ordering::Acquire);
                        if p.is_null() {
                            return;
                        }
                        // SAFETY: `super::$name` was stored by `bind_slot` with an `extern "C"`
                        // GL entry point of this exact signature.
                        let next: extern "C" fn($($ty),*) = unsafe { call_ptr(p) };
                        hooks!(@invoke $when, $f, $hook, next($($arg),*));
                    }
                )*
            }

            pub(super) fn entry(
                canonical: &[u8],
            ) -> Option<(&'static AtomicPtr<c_void>, *mut c_void, &'static [u8])> {
                $(
                    if canonical == stringify!($name).as_bytes() {
                        return Some((
                            &$name,
                            fns::$name as *mut c_void,
                            concat!(stringify!($name), "\0").as_bytes(),
                        ));
                    }
                )*
                None
            }
        }
    };
    (@invoke before, $f:ident, $hook:expr, $call:expr) => {
        if let Some($f) = current() {
            $hook;
        }
        $call;
    };
    (@invoke after, $f:ident, $hook:expr, $call:expr) => {
        $call;
        if let Some($f) = current() {
            $hook;
        }
    };
}

hooks! {
    // State tracking (after the real call)
    after glActiveTexture(unit: GLenum) => |f| f.on_active_texture(unit);
    after glBindTexture(target: GLenum, texture: GLuint) => |f| f.on_bind_texture(target, texture);
    after glDeleteTextures(n: GLsizei, textures: *const GLuint) => |f| f.on_delete_textures_raw(n, textures);
    after glBindFramebuffer(target: GLenum, fb: GLuint) => |f| f.on_bind_framebuffer(target, fb);
    after glDeleteFramebuffers(n: GLsizei, fbs: *const GLuint) => |f| f.on_delete_framebuffers_raw(n, fbs);
    after glFramebufferTexture(target: GLenum, attachment: GLenum, texture: GLuint, level: GLint) => |f| f.on_framebuffer_attach();
    after glFramebufferTexture2D(target: GLenum, attachment: GLenum, textarget: GLenum, texture: GLuint, level: GLint) => |f| f.on_framebuffer_attach();
    after glFramebufferTexture3D(target: GLenum, attachment: GLenum, textarget: GLenum, texture: GLuint, level: GLint, zoffset: GLint) => |f| f.on_framebuffer_attach();
    after glFramebufferTextureLayer(target: GLenum, attachment: GLenum, texture: GLuint, level: GLint, layer: GLint) => |f| f.on_framebuffer_attach();
    after glFramebufferRenderbuffer(target: GLenum, attachment: GLenum, rbtarget: GLenum, rb: GLuint) => |f| f.on_framebuffer_attach();
    after glLinkProgram(program: GLuint) => |_f| program_changed();
    after glProgramBinary(program: GLuint, binary_format: GLenum, binary: *const c_void, length: GLsizei) => |_f| program_changed();
    after glDeleteProgram(program: GLuint) => |_f| program_changed();

    // Draws (barrier check before the real call)
    before glDrawArrays(mode: GLenum, first: GLint, count: GLsizei) => |f| f.before_draw();
    before glDrawElements(mode: GLenum, count: GLsizei, ty: GLenum, indices: *const c_void) => |f| f.before_draw();
    before glDrawRangeElements(mode: GLenum, start: GLuint, end: GLuint, count: GLsizei, ty: GLenum, indices: *const c_void) => |f| f.before_draw();
    before glDrawArraysInstanced(mode: GLenum, first: GLint, count: GLsizei, instances: GLsizei) => |f| f.before_draw();
    before glDrawElementsInstanced(mode: GLenum, count: GLsizei, ty: GLenum, indices: *const c_void, instances: GLsizei) => |f| f.before_draw();
    before glDrawElementsBaseVertex(mode: GLenum, count: GLsizei, ty: GLenum, indices: *const c_void, base: GLint) => |f| f.before_draw();
    before glDrawRangeElementsBaseVertex(mode: GLenum, start: GLuint, end: GLuint, count: GLsizei, ty: GLenum, indices: *const c_void, base: GLint) => |f| f.before_draw();
    before glDrawElementsInstancedBaseVertex(mode: GLenum, count: GLsizei, ty: GLenum, indices: *const c_void, instances: GLsizei, base: GLint) => |f| f.before_draw();
    before glMultiDrawArrays(mode: GLenum, first: *const GLint, count: *const GLsizei, drawcount: GLsizei) => |f| f.before_draw();
    before glMultiDrawElements(mode: GLenum, count: *const GLsizei, ty: GLenum, indices: *const *const c_void, drawcount: GLsizei) => |f| f.before_draw();
    before glMultiDrawElementsBaseVertex(mode: GLenum, count: *const GLsizei, ty: GLenum, indices: *const *const c_void, drawcount: GLsizei, base: *const GLint) => |f| f.before_draw();
    before glDrawArraysIndirect(mode: GLenum, indirect: *const c_void) => |f| f.before_draw();
    before glDrawElementsIndirect(mode: GLenum, ty: GLenum, indirect: *const c_void) => |f| f.before_draw();
    before glDrawTransformFeedback(mode: GLenum, id: GLuint) => |f| f.before_draw();
    before glDrawTransformFeedbackStream(mode: GLenum, id: GLuint, stream: GLuint) => |f| f.before_draw();
    before glEnd() => |f| f.before_end();
}

/// Wrap `name` outside `resolved` when `VMMATE_GL_FEEDBACK` is on.
///
/// Exact canonical names fall back to `dlsym(RTLD_DEFAULT, canonical)` when `resolved` is null.
/// ARB/EXT names are wrapped only when `resolved` is already non-null (from `glcompat`'s
/// wrappers or `ALIASES`), so previously unexported ARB/EXT names continue resolving to null.
pub(super) fn wrap(name: &[u8], resolved: *mut c_void) -> *mut c_void {
    if !enabled() {
        return resolved;
    }
    if let Some((slot, wrapper, cstr)) = wrap_table::entry(name) {
        let target = if !resolved.is_null() {
            resolved
        } else {
            // SAFETY: `cstr` is NUL-terminated; RTLD_DEFAULT searches the linked OpenGL framework.
            unsafe { libc::dlsym(libc::RTLD_DEFAULT, cstr.as_ptr().cast()) }
        };
        return bind_slot(slot, wrapper, target);
    }
    if !resolved.is_null()
        && let Some(base) = name
            .strip_suffix(b"ARB")
            .or_else(|| name.strip_suffix(b"EXT"))
        && let Some((slot, wrapper, _)) = wrap_table::entry(base)
    {
        return bind_slot(slot, wrapper, resolved);
    }
    resolved
}

#[cfg(test)]
pub(super) fn next_of(canonical: &[u8]) -> Option<*mut c_void> {
    let (slot, _, _) = wrap_table::entry(canonical)?;
    let p = slot.load(Ordering::Acquire);
    (!p.is_null()).then_some(p)
}
