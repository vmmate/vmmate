//! OpenGL compatibility profile over Apple's 4.1 core profile, for winemagic.
//!
//! Windows drivers answer a compatibility-profile request (any 3.2+ version) with their
//! newest compatibility context; macOS has none above 2.1, so such apps used to get no
//! context at all. winemagic now gives them a 4.1 core context plus this
//! layer, which restores the compatibility behaviour they rely on. Measured on Luanti 5.17
//! (Irrlicht's OpenGL 3 driver, the one Windows users get):
//!
//! - the context must *say* it is a compatibility context (`GL_CONTEXT_PROFILE_MASK`,
//!   `GL_ARB_compatibility`), or the driver refuses it;
//! - vertex attributes and indices are drawn straight from client memory, with no vertex
//!   array object bound (both errors in core).
//!
//! Its shaders are GLSL ES 1.00 (`#version 100`), which Apple's 4.1 core compiles as-is.
//!
//! Entry points: Wine resolves every GL function through the driver's `get_proc_address`;
//! the C glue asks [`vmm_gl_get_proc_address`] first, so the wrappers below replace the
//! framework functions for every context. They cost one thread-local read for contexts
//! without the layer (legacy 2.1 and plain core contexts pass straight through).
//!
//! Client arrays: at draw time, the referenced vertex range (and client indices) is copied
//! into a per-context streaming buffer (a ring, orphaned when it wraps, written through an
//! unsynchronised mapping), attributes are pointed at it, and the app-visible bindings are
//! restored. No allocation per call: the ring and scratch space only grow.
//!
//! Fixed function (matrix stacks, immediate mode, texture environment, alpha test, fog,
//! lighting, display lists, wide lines) is `glcompat/ff.rs` + `ffapi.rs`; fixed-function
//! GLSL built-ins `glsl.rs`; legacy texture formats `tex.rs`. Legacy (pre-3.0) context
//! requests get this layer too (`gl::vmm_gl_legacy_mode`). Not yet (see
//! docs/designs/gl-compat.md): client arrays with instanced draws, glPushAttrib, raster
//! position/bitmaps, texgen.

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

mod feedback;
#[cfg(test)]
mod feedbacktests;
mod ff;
mod ffapi;
mod ffmath;
#[cfg(test)]
mod fftests;
mod glsl;
#[cfg(test)]
mod glsltests;
#[cfg(test)]
mod legacytests;
mod tex;
#[cfg(test)]
mod textests;

pub(crate) use feedback::Feedback;

type GLenum = u32;
type GLuint = u32;
type GLint = i32;
type GLsizei = i32;
type GLboolean = u8;
type GLsizeiptr = isize;
type GLintptr = isize;
type GLbitfield = u32;

#[link(name = "OpenGL", kind = "framework")]
unsafe extern "C" {
    fn glGetIntegerv(pname: GLenum, out: *mut GLint);
    fn glGetString(name: GLenum) -> *const u8;
    fn glGetStringi(name: GLenum, index: GLuint) -> *const u8;
    fn glGetError() -> GLenum;
    fn glGenVertexArrays(n: GLsizei, ids: *mut GLuint);
    fn glBindVertexArray(id: GLuint);
    fn glDeleteVertexArrays(n: GLsizei, ids: *const GLuint);
    fn glGenBuffers(n: GLsizei, ids: *mut GLuint);
    fn glBindBuffer(target: GLenum, id: GLuint);
    fn glDeleteBuffers(n: GLsizei, ids: *const GLuint);
    fn glBufferData(target: GLenum, size: GLsizeiptr, data: *const c_void, usage: GLenum);
    fn glMapBufferRange(
        target: GLenum,
        offset: GLintptr,
        len: GLsizeiptr,
        access: GLbitfield,
    ) -> *mut c_void;
    fn glUnmapBuffer(target: GLenum) -> GLboolean;
    fn glGetBufferSubData(target: GLenum, offset: GLintptr, size: GLsizeiptr, out: *mut c_void);
    fn glVertexAttribPointer(
        index: GLuint,
        size: GLint,
        ty: GLenum,
        normalized: GLboolean,
        stride: GLsizei,
        ptr: *const c_void,
    );
    fn glVertexAttribIPointer(
        index: GLuint,
        size: GLint,
        ty: GLenum,
        stride: GLsizei,
        ptr: *const c_void,
    );
    fn glEnableVertexAttribArray(index: GLuint);
    fn glDisableVertexAttribArray(index: GLuint);
    fn glGetVertexAttribPointerv(index: GLuint, pname: GLenum, out: *mut *mut c_void);
    fn glDrawArrays(mode: GLenum, first: GLint, count: GLsizei);
    fn glDrawElements(mode: GLenum, count: GLsizei, ty: GLenum, indices: *const c_void);
    fn glDrawRangeElements(
        mode: GLenum,
        start: GLuint,
        end: GLuint,
        count: GLsizei,
        ty: GLenum,
        indices: *const c_void,
    );
    fn glDrawArraysInstanced(mode: GLenum, first: GLint, count: GLsizei, instances: GLsizei);
    fn glDrawElementsInstanced(
        mode: GLenum,
        count: GLsizei,
        ty: GLenum,
        indices: *const c_void,
        instances: GLsizei,
    );
    fn glDrawElementsBaseVertex(
        mode: GLenum,
        count: GLsizei,
        ty: GLenum,
        indices: *const c_void,
        base: GLint,
    );
    fn glLineWidth(width: f32);
    fn glHint(target: GLenum, mode: GLenum);
    fn glShaderSource(shader: GLuint, count: GLsizei, src: *const *const u8, len: *const GLint);
    fn glGetShaderiv(shader: GLuint, pname: GLenum, out: *mut GLint);
    fn glCompileShader(shader: GLuint);
    fn glLinkProgram(program: GLuint);
    fn glIsProgram(program: GLuint) -> GLboolean;
    fn glGetProgramiv(program: GLuint, pname: GLenum, out: *mut GLint);
}

const GL_EXTENSIONS: GLenum = 0x1F03;
const GL_NUM_EXTENSIONS: GLenum = 0x821D;
const GL_CONTEXT_FLAGS: GLenum = 0x821E;
const GL_CONTEXT_PROFILE_MASK: GLenum = 0x9126;
const GL_CONTEXT_COMPATIBILITY_PROFILE_BIT: GLint = 2;
const GL_CONTEXT_FLAG_FORWARD_COMPATIBLE_BIT: GLint = 1;
const GL_VERTEX_ARRAY_BINDING: GLenum = 0x85B5;
const GL_ARRAY_BUFFER: GLenum = 0x8892;
const GL_ELEMENT_ARRAY_BUFFER: GLenum = 0x8893;
const GL_STREAM_DRAW: GLenum = 0x88E0;
const GL_MAP_WRITE_BIT: GLbitfield = 0x2;
const GL_MAP_INVALIDATE_RANGE_BIT: GLbitfield = 0x4;
const GL_MAP_UNSYNCHRONIZED_BIT: GLbitfield = 0x20;
const GL_VERTEX_ATTRIB_ARRAY_POINTER: GLenum = 0x8645;
const GL_UNSIGNED_BYTE: GLenum = 0x1401;
const GL_UNSIGNED_SHORT: GLenum = 0x1403;
const GL_UNSIGNED_INT: GLenum = 0x1405;
const GL_BGRA: GLint = 0x80E1;

/// Extensions a Windows compatibility context lists that 4.1 core has as core features
/// (legacy apps check for them by name; their ARB/EXT entry points resolve to the core
/// functions, see `ALIASES`), then GL_ARB_compatibility (Irrlicht and others look for it).
/// Added only when the framework does not list them already.
const ADDED_EXTENSIONS: &[&[u8]] = &[
    b"GL_ARB_multitexture\0",
    b"GL_ARB_texture_env_add\0",
    b"GL_EXT_texture_env_add\0",
    // texture combiners (glcompat/ff.rs `Combine`): Torque-era games refuse to start
    // without them (Penny Arcade Adventures, games-steam.md)
    b"GL_ARB_texture_env_combine\0",
    b"GL_EXT_texture_env_combine\0",
    b"GL_ARB_texture_env_dot3\0",
    b"GL_EXT_texture_env_dot3\0",
    b"GL_ARB_texture_env_crossbar\0",
    b"GL_ARB_vertex_buffer_object\0",
    b"GL_ARB_pixel_buffer_object\0",
    b"GL_ARB_vertex_array_object\0",
    b"GL_ARB_map_buffer_range\0",
    b"GL_ARB_framebuffer_object\0",
    b"GL_EXT_framebuffer_object\0",
    b"GL_EXT_framebuffer_blit\0",
    b"GL_EXT_framebuffer_multisample\0",
    b"GL_ARB_texture_non_power_of_two\0",
    b"GL_ARB_texture_rectangle\0",
    b"GL_ARB_texture_float\0",
    b"GL_ARB_texture_compression\0",
    b"GL_ARB_texture_border_clamp\0",
    b"GL_ARB_texture_mirrored_repeat\0",
    b"GL_EXT_texture_edge_clamp\0",
    b"GL_SGIS_texture_edge_clamp\0",
    b"GL_SGIS_generate_mipmap\0",
    b"GL_EXT_texture_lod_bias\0",
    b"GL_EXT_texture3D\0",
    b"GL_ARB_depth_texture\0",
    b"GL_EXT_bgra\0",
    b"GL_EXT_blend_color\0",
    b"GL_EXT_blend_minmax\0",
    b"GL_EXT_blend_subtract\0",
    b"GL_EXT_blend_func_separate\0",
    b"GL_EXT_stencil_wrap\0",
    b"GL_ARB_occlusion_query\0",
    b"GL_ARB_shading_language_100\0",
    b"GL_ARB_window_pos\0",
    // core since 3.1 / 1.2: Windows compatibility drivers list them, and loaders such as
    // glad fetch glDrawArraysInstancedARB / glDrawRangeElementsEXT only when they are listed
    // (0 A.D. called a null glDrawArraysInstancedARB; the names reach the wrappers below)
    b"GL_ARB_draw_instanced\0",
    b"GL_EXT_draw_instanced\0",
    b"GL_EXT_draw_range_elements\0",
    b"GL_ARB_compatibility\0",
];

/// Core functions whose ARB/EXT spellings (from the extensions above) are the same
/// function; those names resolve to the core entry point.
const ALIASES: &[&[u8]] = &[
    b"glGenBuffers",
    b"glBufferData",
    b"glBufferSubData",
    b"glGetBufferSubData",
    b"glMapBuffer",
    b"glUnmapBuffer",
    b"glGetBufferParameteriv",
    b"glGetBufferPointerv",
    b"glIsBuffer",
    b"glGenFramebuffers",
    b"glDeleteFramebuffers",
    b"glBindFramebuffer",
    b"glIsFramebuffer",
    b"glCheckFramebufferStatus",
    b"glFramebufferTexture1D",
    b"glFramebufferTexture2D",
    b"glFramebufferTexture3D",
    b"glFramebufferRenderbuffer",
    b"glGetFramebufferAttachmentParameteriv",
    b"glGenRenderbuffers",
    b"glDeleteRenderbuffers",
    b"glBindRenderbuffer",
    b"glIsRenderbuffer",
    b"glRenderbufferStorage",
    b"glRenderbufferStorageMultisample",
    b"glGetRenderbufferParameteriv",
    b"glGenerateMipmap",
    b"glBlitFramebuffer",
    b"glBlendColor",
    b"glBlendEquation",
    b"glBlendEquationSeparate",
    b"glBlendFuncSeparate",
    b"glCompressedTexImage1D",
    b"glCompressedTexImage2D",
    b"glCompressedTexImage3D",
    b"glCompressedTexSubImage1D",
    b"glCompressedTexSubImage2D",
    b"glCompressedTexSubImage3D",
    b"glGetCompressedTexImage",
    b"glGenQueries",
    b"glDeleteQueries",
    b"glIsQuery",
    b"glBeginQuery",
    b"glEndQuery",
    b"glGetQueryiv",
    b"glGetQueryObjectiv",
    b"glGetQueryObjectuiv",
];
const MAX_ATTRIBS: usize = 16;
const STREAM_INITIAL: usize = 1 << 20;
const ALIGN: usize = 16;

static DEBUG: AtomicBool = AtomicBool::new(false);
static DEBUG_LINES: AtomicU32 = AtomicU32::new(0);

/// Debug mode (winemagic's `+winemagic` Wine channel): draws log GL errors to stderr.
/// It consumes the app's pending GL errors, so it is for diagnosis only.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_gl_set_debug(on: i32) {
    DEBUG.store(on != 0, Ordering::Relaxed);
}

fn debug_errors(what: &str, when: &str) {
    // SAFETY: a context is current (only called from draw wrappers of a compat context).
    let e = unsafe { glGetError() };
    if e != 0 && DEBUG_LINES.fetch_add(1, Ordering::Relaxed) < 200 {
        eprintln!("winemagic glcompat: GL error {e:#x} {when} {what}");
    }
}

/// One vertex attribute sourced from client memory (default vertex array only).
#[derive(Clone, Copy)]
struct ClientAttrib {
    ptr: usize,
    size: GLint,
    ty: GLenum,
    normalized: GLboolean,
    stride: GLsizei,
    integer: bool,
}

impl ClientAttrib {
    const NONE: Self = Self {
        ptr: 0,
        size: 4,
        ty: 0x1406,
        normalized: 0,
        stride: 0,
        integer: false,
    };

    /// Bytes of one element (what a tightly packed stride is).
    fn elem_size(&self) -> usize {
        match self.ty {
            // packed formats: one 32-bit word whatever the size
            0x8368 | 0x8D9F | 0x8C3B => 4,
            ty => {
                let comps = if self.size == GL_BGRA {
                    4
                } else {
                    self.size.clamp(1, 4) as usize
                };
                comps * type_size(ty)
            }
        }
    }

    fn stride(&self) -> usize {
        if self.stride > 0 {
            self.stride as usize
        } else {
            self.elem_size()
        }
    }
}

fn type_size(ty: GLenum) -> usize {
    match ty {
        0x1400 | 0x1401 => 1,          // BYTE, UNSIGNED_BYTE
        0x1402 | 0x1403 | 0x140B => 2, // SHORT, UNSIGNED_SHORT, HALF_FLOAT
        0x140A => 8,                   // DOUBLE
        _ => 4,                        // INT, UNSIGNED_INT, FLOAT, FIXED
    }
}

/// A run of client attributes copied together (interleaved arrays share one copy).
#[derive(Clone, Copy, Default)]
struct Group {
    lo: usize,
    hi: usize,
    stride: usize,
    dst: usize,
}

/// Per-context compatibility state. Lives in the context record; touched only by the
/// thread the context is current on.
pub struct Compat {
    ready: bool,
    default_vao: GLuint,
    /// The vertex array the app believes is bound (0 = the default one).
    app_vao: GLuint,
    /// The app's GL_ARRAY_BUFFER binding.
    array_buffer: GLuint,
    /// The default vertex array's GL_ELEMENT_ARRAY_BUFFER binding.
    element_buffer: GLuint,
    enabled: u32,
    client: u32,
    attribs: [ClientAttrib; MAX_ATTRIBS],
    stream: GLuint,
    stream_size: usize,
    stream_pos: usize,
    real_ext_count: GLuint,
    /// ADDED_EXTENSIONS entries the framework lacks (GL_ARB_compatibility last).
    added: Vec<&'static [u8]>,
    /// GL_EXTENSIONS as one string (core contexts have none), built once.
    ext_string: Vec<u8>,
    /// Index readback when indices live in a buffer but attributes in client memory.
    scratch: Vec<u8>,
    /// Shader source being translated (reused).
    shader_src: Vec<u8>,
    /// Fixed-function state (ff.rs).
    ff: ff::Ff,
    /// Legacy texture formats (tex.rs).
    tex: tex::Tex,
}

impl Compat {
    pub fn new() -> Box<Self> {
        Box::new(Self {
            ready: false,
            default_vao: 0,
            app_vao: 0,
            array_buffer: 0,
            element_buffer: 0,
            enabled: 0,
            client: 0,
            attribs: [ClientAttrib::NONE; MAX_ATTRIBS],
            stream: 0,
            stream_size: 0,
            stream_pos: 0,
            real_ext_count: 0,
            added: Vec::new(),
            ext_string: Vec::new(),
            scratch: Vec::new(),
            shader_src: Vec::new(),
            ff: ff::Ff::new(),
            tex: tex::Tex::default(),
        })
    }

    /// First make-current: the default vertex array (bound, as in a fresh compatibility
    /// context) and the extension list.
    fn init(&mut self) {
        if self.ready {
            return;
        }
        self.ready = true;
        // SAFETY: this context is current on this thread.
        unsafe {
            glGenVertexArrays(1, &mut self.default_vao);
            glBindVertexArray(self.default_vao);
            let mut n = 0;
            glGetIntegerv(GL_NUM_EXTENSIONS, &mut n);
            self.real_ext_count = n.max(0) as GLuint;
            for i in 0..self.real_ext_count {
                let s = glGetStringi(GL_EXTENSIONS, i);
                if !s.is_null() {
                    self.ext_string
                        .extend_from_slice(std::ffi::CStr::from_ptr(s.cast()).to_bytes());
                    self.ext_string.push(b' ');
                }
            }
        }
        let listed = |e: &[u8]| {
            self.ext_string
                .split(|&b| b == b' ')
                .any(|x| x == &e[..e.len() - 1])
        };
        let added: Vec<&'static [u8]> = ADDED_EXTENSIONS
            .iter()
            .copied()
            .filter(|e| !listed(e))
            .collect();
        for e in &added {
            self.ext_string.extend_from_slice(&e[..e.len() - 1]);
            self.ext_string.push(b' ');
        }
        // One string, NUL-terminated (the trailing space becomes the terminator).
        if let Some(last) = self.ext_string.last_mut() {
            *last = 0;
        } else {
            self.ext_string.push(0);
        }
        self.added = added;
    }

    fn default_bound(&self) -> bool {
        self.app_vao == 0
    }

    fn client_attribs(&self) -> u32 {
        if self.default_bound() {
            self.client & self.enabled
        } else {
            0
        }
    }

    /// Whether enabled attributes other than client ones are in use (they keep their own
    /// buffers, so vertex numbering must stay absolute).
    fn mixed(&self) -> bool {
        self.enabled & !self.client != 0
    }

    /// Reserve `len` bytes in the streaming buffer (bound to GL_ARRAY_BUFFER on return)
    /// and map them for writing.
    unsafe fn stream_map(&mut self, len: usize) -> Option<(usize, *mut u8)> {
        // SAFETY: this context is current on this thread (the caller's contract), for every call in the body.
        unsafe {
            if self.stream == 0 {
                glGenBuffers(1, &mut self.stream);
            }
            glBindBuffer(GL_ARRAY_BUFFER, self.stream);
            if self.stream_pos + len > self.stream_size {
                if len > self.stream_size {
                    self.stream_size = len.next_power_of_two().max(STREAM_INITIAL);
                }
                // Orphan: the GPU keeps the old storage for draws in flight.
                glBufferData(
                    GL_ARRAY_BUFFER,
                    self.stream_size as GLsizeiptr,
                    std::ptr::null(),
                    GL_STREAM_DRAW,
                );
                self.stream_pos = 0;
            }
            let off = self.stream_pos;
            let p = glMapBufferRange(
                GL_ARRAY_BUFFER,
                off as GLintptr,
                len as GLsizeiptr,
                GL_MAP_WRITE_BIT | GL_MAP_INVALIDATE_RANGE_BIT | GL_MAP_UNSYNCHRONIZED_BIT,
            );
            if p.is_null() {
                return None;
            }
            self.stream_pos = (off + len + ALIGN - 1) & !(ALIGN - 1);
            Some((off, p.cast()))
        }
    }

    /// Copy vertices `first ..= last` of every enabled client attribute (plus `indices`
    /// bytes, if any) into the stream, point the attributes at the copies, and leave the
    /// copied indices bound as the element buffer. Returns the indices' buffer offset.
    ///
    /// # Safety
    /// This context is current; client pointers are valid for the vertex range (the
    /// app's contract, as in a compatibility context).
    unsafe fn upload(&mut self, first: usize, last: usize, indices: &[u8]) -> Option<usize> {
        let mask = self.client_attribs();
        let count = last + 1 - first;
        let mut groups = [Group::default(); MAX_ATTRIBS];
        let mut member = [usize::MAX; MAX_ATTRIBS];
        let mut ngroups = 0;
        for (i, &a) in self.attribs.iter().enumerate() {
            if mask & (1 << i) == 0 || a.ptr == 0 {
                continue;
            }
            let (lo, hi, stride) = (a.ptr, a.ptr + a.elem_size(), a.stride());
            // Interleaved: members of one group fit in one stride window, so a single
            // copy of (count - 1) * stride + (hi - lo) bytes from `lo` covers them all.
            let hit = groups[..ngroups].iter().position(|g| {
                a.stride > 0 && g.stride == stride && g.hi.max(hi) - g.lo.min(lo) <= stride
            });
            let gi = match hit {
                Some(gi) => {
                    let g = &mut groups[gi];
                    g.lo = g.lo.min(lo);
                    g.hi = g.hi.max(hi);
                    gi
                }
                _ => {
                    groups[ngroups] = Group {
                        lo,
                        hi,
                        stride,
                        dst: 0,
                    };
                    ngroups += 1;
                    ngroups - 1
                }
            };
            member[i] = gi;
        }
        let mut total = 0;
        for g in &mut groups[..ngroups] {
            g.dst = total;
            total += ((count - 1) * g.stride + (g.hi - g.lo) + ALIGN - 1) & !(ALIGN - 1);
        }
        let idx_dst = total;
        total += indices.len();
        if total == 0 {
            return Some(0);
        }
        // SAFETY: per the contract; the mapping holds `total` bytes.
        unsafe {
            let (base, map) = self.stream_map(total)?;
            for g in &groups[..ngroups] {
                let len = (count - 1) * g.stride + (g.hi - g.lo);
                let src = (g.lo + first * g.stride) as *const u8;
                std::ptr::copy_nonoverlapping(src, map.add(g.dst), len);
            }
            if !indices.is_empty() {
                std::ptr::copy_nonoverlapping(indices.as_ptr(), map.add(idx_dst), indices.len());
            }
            glUnmapBuffer(GL_ARRAY_BUFFER);
            for i in 0..MAX_ATTRIBS {
                if member[i] == usize::MAX {
                    continue;
                }
                let a = self.attribs[i];
                let g = groups[member[i]];
                let off = (base + g.dst + (a.ptr - g.lo)) as *const c_void;
                if a.integer {
                    glVertexAttribIPointer(i as GLuint, a.size, a.ty, a.stride, off);
                } else {
                    glVertexAttribPointer(i as GLuint, a.size, a.ty, a.normalized, a.stride, off);
                }
            }
            if !indices.is_empty() {
                glBindBuffer(GL_ELEMENT_ARRAY_BUFFER, self.stream);
            }
            glBindBuffer(GL_ARRAY_BUFFER, self.array_buffer);
            Some(base + idx_dst)
        }
    }

    /// glDrawElements* with client attributes and/or client indices.
    ///
    /// # Safety
    /// This context is current; the app's pointers are valid as in a compatibility context.
    unsafe fn draw_elements(
        &mut self,
        mode: GLenum,
        count: GLsizei,
        ty: GLenum,
        indices: *const c_void,
        range: Option<(GLuint, GLuint)>,
    ) {
        if count <= 0 {
            return;
        }
        let isz = match ty {
            GL_UNSIGNED_BYTE => 1,
            GL_UNSIGNED_SHORT => 2,
            GL_UNSIGNED_INT => 4,
            _ => return, // INVALID_ENUM in GL; nothing sensible to draw
        };
        let bytes = count as usize * isz;
        let client_indices = self.element_buffer == 0;
        // SAFETY: per the contract (client index memory holds `bytes`).
        let idx: &[u8] = unsafe {
            if client_indices {
                std::slice::from_raw_parts(indices.cast(), bytes)
            } else if self.client_attribs() != 0 && range.is_none() {
                // Indices in a buffer, attributes in client memory: read them back to
                // find the vertex range (rare; scratch space is reused).
                self.scratch.resize(bytes, 0);
                glGetBufferSubData(
                    GL_ELEMENT_ARRAY_BUFFER,
                    indices as GLintptr,
                    bytes as GLsizeiptr,
                    self.scratch.as_mut_ptr().cast(),
                );
                std::slice::from_raw_parts(self.scratch.as_ptr(), bytes)
            } else {
                &[]
            }
        };
        let (mut lo, hi) = if self.client_attribs() == 0 {
            (0, 0)
        } else if let Some((s, e)) = range {
            (s as usize, e as usize)
        } else {
            index_range(idx, isz)
        };
        if self.mixed() {
            lo = 0;
        }
        let upload_idx = if client_indices { idx } else { &[] };
        let off = if self.client_attribs() != 0 || client_indices {
            // SAFETY: per the contract.
            match unsafe { self.upload(lo, hi.max(lo), upload_idx) } {
                Some(o) => o,
                None => return,
            }
        } else {
            0
        };
        let ptr = if client_indices {
            off as *const c_void
        } else {
            indices
        };
        // SAFETY: the context is current; the element buffer holds the indices.
        unsafe {
            if lo > 0 {
                glDrawElementsBaseVertex(mode, count, ty, ptr, -(lo as GLint));
            } else {
                glDrawElements(mode, count, ty, ptr);
            }
            if client_indices {
                glBindBuffer(GL_ELEMENT_ARRAY_BUFFER, 0);
            }
        }
    }
}

/// Smallest and largest index in `idx` (elements of `isz` bytes, native endian).
fn index_range(idx: &[u8], isz: usize) -> (usize, usize) {
    let (mut lo, mut hi) = (usize::MAX, 0usize);
    let mut see = |v: usize| {
        lo = lo.min(v);
        hi = hi.max(v);
    };
    match isz {
        1 => idx.iter().for_each(|&b| see(b as usize)),
        2 => idx
            .as_chunks::<2>()
            .0
            .iter()
            .for_each(|c| see(u16::from_ne_bytes(*c) as usize)),
        _ => idx
            .as_chunks::<4>()
            .0
            .iter()
            .for_each(|c| see(u32::from_ne_bytes(*c) as usize)),
    }
    if lo == usize::MAX { (0, 0) } else { (lo, hi) }
}

thread_local! {
    static CURRENT: Cell<*mut Compat> = const { Cell::new(std::ptr::null_mut()) };
}

/// Make `compat` (null: none) the layer state of this thread's current context, setting
/// it up on first use. Called right after the context is made current.
///
/// # Safety
/// `compat` is null or belongs to the context just made current on this thread.
pub unsafe fn set_current(compat: *mut Compat) {
    // SAFETY: per the contract.
    if let Some(c) = unsafe { compat.as_mut() } {
        c.init();
    }
    CURRENT.with(|c| c.set(compat));
}

/// Forget `compat` if it is this thread's current one (its context is being destroyed).
pub fn forget(compat: *mut Compat) {
    CURRENT.with(|c| {
        if c.get() == compat {
            c.set(std::ptr::null_mut());
        }
    });
}

#[inline]
fn current<'a>() -> Option<&'a mut Compat> {
    // SAFETY: the pointer is set only by set_current for the context current on this
    // thread, and cleared before that context is destroyed.
    CURRENT.with(|c| unsafe { c.get().as_mut() })
}

// ---- wrappers (resolved through vmm_gl_get_proc_address) ----

extern "C" fn w_get_integerv(pname: GLenum, out: *mut GLint) {
    if let Some(c) = current()
        && !out.is_null()
    {
        let mut v = [0.0f64; 16];
        if let Some(n) = c.ff.get(pname, &mut v) {
            for (k, x) in v.iter().take(n).enumerate() {
                // SAFETY: the app's buffer holds the query's values.
                unsafe { *out.add(k) = x.round() as GLint };
            }
            return;
        }
    }
    // SAFETY: GL's contract; `out` is the app's.
    unsafe { glGetIntegerv(pname, out) };
    let Some(c) = current() else { return };
    if out.is_null() {
        return;
    }
    // SAFETY: as above.
    unsafe {
        match pname {
            GL_CONTEXT_PROFILE_MASK => *out = GL_CONTEXT_COMPATIBILITY_PROFILE_BIT,
            GL_CONTEXT_FLAGS => *out &= !GL_CONTEXT_FLAG_FORWARD_COMPATIBLE_BIT,
            GL_NUM_EXTENSIONS => *out = (c.real_ext_count as usize + c.added.len()) as GLint,
            GL_VERTEX_ARRAY_BINDING => *out = c.app_vao as GLint,
            _ => {}
        }
    }
}

extern "C" fn w_get_string(name: GLenum) -> *const u8 {
    match current() {
        Some(c) if name == GL_EXTENSIONS => c.ext_string.as_ptr(),
        // SAFETY: GL's contract.
        _ => unsafe { glGetString(name) },
    }
}

extern "C" fn w_get_stringi(name: GLenum, index: GLuint) -> *const u8 {
    match current() {
        Some(c)
            if name == GL_EXTENSIONS
                && index >= c.real_ext_count
                && ((index - c.real_ext_count) as usize) < c.added.len() =>
        {
            c.added[(index - c.real_ext_count) as usize].as_ptr()
        }
        // SAFETY: GL's contract.
        _ => unsafe { glGetStringi(name, index) },
    }
}

extern "C" fn w_bind_vertex_array(id: GLuint) {
    match current() {
        Some(c) => {
            c.app_vao = id;
            // SAFETY: GL's contract.
            unsafe { glBindVertexArray(if id == 0 { c.default_vao } else { id }) };
        }
        // SAFETY: GL's contract.
        None => unsafe { glBindVertexArray(id) },
    }
}

extern "C" fn w_delete_vertex_arrays(n: GLsizei, ids: *const GLuint) {
    // SAFETY: GL's contract.
    unsafe { glDeleteVertexArrays(n, ids) };
    let Some(c) = current() else { return };
    if ids.is_null() || n <= 0 || c.app_vao == 0 {
        return;
    }
    // SAFETY: the app passes n names.
    let ids = unsafe { std::slice::from_raw_parts(ids, n as usize) };
    if ids.contains(&c.app_vao) {
        // Deleting the bound array reverts to array 0: the default one.
        c.app_vao = 0;
        // SAFETY: GL's contract.
        unsafe { glBindVertexArray(c.default_vao) };
    }
}

extern "C" fn w_bind_buffer(target: GLenum, id: GLuint) {
    if let Some(c) = current() {
        match target {
            GL_ARRAY_BUFFER => c.array_buffer = id,
            GL_ELEMENT_ARRAY_BUFFER if c.default_bound() => c.element_buffer = id,
            _ => {}
        }
    }
    // SAFETY: GL's contract.
    unsafe { glBindBuffer(target, id) };
}

extern "C" fn w_delete_buffers(n: GLsizei, ids: *const GLuint) {
    if let Some(c) = current()
        && !ids.is_null()
        && n > 0
    {
        // SAFETY: the app passes n names.
        let ids = unsafe { std::slice::from_raw_parts(ids, n as usize) };
        if ids.contains(&c.array_buffer) {
            c.array_buffer = 0;
        }
        if c.default_bound() && ids.contains(&c.element_buffer) {
            c.element_buffer = 0;
        }
    }
    // SAFETY: GL's contract.
    unsafe { glDeleteBuffers(n, ids) };
}

impl Compat {
    /// Record a client-memory attribute; false: not one (pass through).
    fn record_client(&mut self, index: GLuint, a: ClientAttrib) -> bool {
        if !self.default_bound() || index as usize >= MAX_ATTRIBS {
            return false;
        }
        let bit = 1 << index;
        if self.array_buffer != 0 {
            self.client &= !bit;
            return false;
        }
        self.attribs[index as usize] = a;
        self.client |= bit;
        true
    }

    /// glVertexAttribPointer semantics (fixed-function arrays use it too).
    fn attrib_pointer(
        &mut self,
        index: GLuint,
        size: GLint,
        ty: GLenum,
        normalized: GLboolean,
        stride: GLsizei,
        ptr: *const c_void,
    ) {
        let a = ClientAttrib {
            ptr: ptr as usize,
            size,
            ty,
            normalized,
            stride,
            integer: false,
        };
        if !self.record_client(index, a) {
            // SAFETY: GL's contract.
            unsafe { glVertexAttribPointer(index, size, ty, normalized, stride, ptr) };
        }
    }

    /// glEnable/DisableVertexAttribArray semantics.
    fn enable_attrib(&mut self, index: GLuint, on: bool) {
        if self.default_bound() && (index as usize) < MAX_ATTRIBS {
            if on {
                self.enabled |= 1 << index;
            } else {
                self.enabled &= !(1 << index);
            }
        }
        // SAFETY: GL's contract.
        unsafe {
            if on {
                glEnableVertexAttribArray(index)
            } else {
                glDisableVertexAttribArray(index)
            }
        }
    }
}

extern "C" fn w_vertex_attrib_pointer(
    index: GLuint,
    size: GLint,
    ty: GLenum,
    normalized: GLboolean,
    stride: GLsizei,
    ptr: *const c_void,
) {
    match current() {
        Some(c) => c.attrib_pointer(index, size, ty, normalized, stride, ptr),
        // SAFETY: GL's contract.
        None => unsafe { glVertexAttribPointer(index, size, ty, normalized, stride, ptr) },
    }
}

extern "C" fn w_vertex_attrib_ipointer(
    index: GLuint,
    size: GLint,
    ty: GLenum,
    stride: GLsizei,
    ptr: *const c_void,
) {
    let a = ClientAttrib {
        ptr: ptr as usize,
        size,
        ty,
        normalized: 0,
        stride,
        integer: true,
    };
    if !current().is_some_and(|c| c.record_client(index, a)) {
        // SAFETY: GL's contract.
        unsafe { glVertexAttribIPointer(index, size, ty, stride, ptr) };
    }
}

extern "C" fn w_enable_vertex_attrib_array(index: GLuint) {
    match current() {
        Some(c) => c.enable_attrib(index, true),
        // SAFETY: GL's contract.
        None => unsafe { glEnableVertexAttribArray(index) },
    }
}

extern "C" fn w_disable_vertex_attrib_array(index: GLuint) {
    match current() {
        Some(c) => c.enable_attrib(index, false),
        // SAFETY: GL's contract.
        None => unsafe { glDisableVertexAttribArray(index) },
    }
}

extern "C" fn w_get_vertex_attrib_pointerv(index: GLuint, pname: GLenum, out: *mut *mut c_void) {
    if let Some(c) = current()
        && c.default_bound()
        && pname == GL_VERTEX_ATTRIB_ARRAY_POINTER
        && (index as usize) < MAX_ATTRIBS
        && c.client & (1 << index) != 0
        && !out.is_null()
    {
        // SAFETY: `out` is the app's.
        unsafe { *out = c.attribs[index as usize].ptr as *mut c_void };
        return;
    }
    // SAFETY: GL's contract.
    unsafe { glGetVertexAttribPointerv(index, pname, out) };
}

extern "C" fn w_draw_arrays(mode: GLenum, first: GLint, count: GLsizei) {
    let Some(c) = current() else {
        // SAFETY: GL's contract.
        return unsafe { glDrawArrays(mode, first, count) };
    };
    let debug = DEBUG.load(Ordering::Relaxed);
    if debug {
        debug_errors("glDrawArrays", "before");
    }
    if c.compiling() {
        c.compile_draw(mode, first, count, None);
        if !c.ff.executing() {
            return;
        }
    }
    if c.ff_draw_special(mode, first, count, None) {
        // quads, quad strips, polygons, wide lines: done
    } else if !c.ff_prepare() {
        // no program could be built: nothing to draw
    } else if c.client_attribs() == 0 || count <= 0 || first < 0 {
        // SAFETY: GL's contract.
        unsafe { glDrawArrays(mode, first, count) };
    } else {
        let (lo, start) = if c.mixed() {
            (0, first)
        } else {
            (first as usize, 0)
        };
        // SAFETY: client pointers are valid for the range (the app's contract).
        if unsafe { c.upload(lo, first as usize + count as usize - 1, &[]) }.is_some() {
            // SAFETY: attributes now point into the stream buffer.
            unsafe { glDrawArrays(mode, start, count) };
        }
    }
    if debug {
        debug_errors("glDrawArrays", "after");
    }
}

fn draw_elements_common(
    name: &str,
    mode: GLenum,
    count: GLsizei,
    ty: GLenum,
    indices: *const c_void,
    range: Option<(GLuint, GLuint)>,
) -> bool {
    let Some(c) = current() else { return false };
    let debug = DEBUG.load(Ordering::Relaxed);
    if debug {
        debug_errors(name, "before");
    }
    if c.compiling() {
        c.compile_draw(mode, 0, count, Some((ty, indices)));
        if !c.ff.executing() {
            return true;
        }
    }
    if c.ff_draw_special(mode, 0, count, Some((ty, indices))) || !c.ff_prepare() {
        return true;
    }
    let needs = c.default_bound() && (c.client_attribs() != 0 || c.element_buffer == 0);
    let handled = if needs {
        // SAFETY: the app's pointers are valid as in a compatibility context.
        unsafe { c.draw_elements(mode, count, ty, indices, range) };
        true
    } else {
        false
    };
    if debug && handled {
        debug_errors(name, "after");
    }
    handled
}

extern "C" fn w_draw_elements(mode: GLenum, count: GLsizei, ty: GLenum, indices: *const c_void) {
    if !draw_elements_common("glDrawElements", mode, count, ty, indices, None) {
        // SAFETY: GL's contract.
        unsafe { glDrawElements(mode, count, ty, indices) };
    }
}

extern "C" fn w_draw_range_elements(
    mode: GLenum,
    start: GLuint,
    end: GLuint,
    count: GLsizei,
    ty: GLenum,
    indices: *const c_void,
) {
    let range = (end >= start).then_some((start, end));
    if !draw_elements_common("glDrawRangeElements", mode, count, ty, indices, range) {
        // SAFETY: GL's contract.
        unsafe { glDrawRangeElements(mode, start, end, count, ty, indices) };
    }
}

static INSTANCED_CLIENT: AtomicU32 = AtomicU32::new(0);

/// An instanced draw whose vertex or index data is in client memory: a stream upload cannot
/// cover per-instance attributes (their extent depends on the divisor), and core rejects it
/// (INVALID_OPERATION), so it is skipped and noted (the first few) instead of drawing garbage.
fn instanced_from_client(c: &Compat, name: &str, elements: bool) -> bool {
    let client =
        c.client_attribs() != 0 || (elements && c.default_bound() && c.element_buffer == 0);
    if client && INSTANCED_CLIENT.fetch_add(1, Ordering::Relaxed) < 4 {
        eprintln!("winemagic glcompat: {name} from client arrays is not supported: skipped");
    }
    client
}

/// glDrawArraysInstanced (and its ARB/EXT names): the compatibility state is prepared as for
/// glDrawArrays (fixed-function program, translated built-ins); vertex data comes from buffers.
extern "C" fn w_draw_arrays_instanced(
    mode: GLenum,
    first: GLint,
    count: GLsizei,
    instances: GLsizei,
) {
    let Some(c) = current() else {
        // SAFETY: GL's contract.
        return unsafe { glDrawArraysInstanced(mode, first, count, instances) };
    };
    if !c.ff_prepare() || instanced_from_client(c, "glDrawArraysInstanced", false) {
        return;
    }
    // SAFETY: GL's contract; every enabled attribute is buffer-backed.
    unsafe { glDrawArraysInstanced(mode, first, count, instances) };
    if DEBUG.load(Ordering::Relaxed) {
        debug_errors("glDrawArraysInstanced", "after");
    }
}

/// glDrawElementsInstanced (and its ARB/EXT names), as [`w_draw_arrays_instanced`]; the
/// indices come from the bound element buffer.
extern "C" fn w_draw_elements_instanced(
    mode: GLenum,
    count: GLsizei,
    ty: GLenum,
    indices: *const c_void,
    instances: GLsizei,
) {
    let Some(c) = current() else {
        // SAFETY: GL's contract.
        return unsafe { glDrawElementsInstanced(mode, count, ty, indices, instances) };
    };
    if !c.ff_prepare() || instanced_from_client(c, "glDrawElementsInstanced", true) {
        return;
    }
    // SAFETY: GL's contract; attributes and indices are buffer-backed.
    unsafe { glDrawElementsInstanced(mode, count, ty, indices, instances) };
    if DEBUG.load(Ordering::Relaxed) {
        debug_errors("glDrawElementsInstanced", "after");
    }
}

extern "C" fn w_line_width(width: f32) {
    // Core contexts on macOS only draw 1-pixel lines and reject wider ones; a
    // compatibility context accepts them (the fixed-function pipeline expands them).
    match current() {
        Some(c) => c.run(ff::Cmd::LineWidth(width)),
        // SAFETY: GL's contract.
        None => unsafe { glLineWidth(width) },
    }
}

extern "C" fn w_hint(target: GLenum, mode: GLenum) {
    // Hints of the fixed-function era (perspective correction, point smoothing, fog,
    // mipmap generation) are INVALID_ENUM in core; they are advisory, so a compatibility
    // context may take them and do nothing (Luanti sets GL_GENERATE_MIPMAP_HINT).
    if current().is_some() && matches!(target, 0x0C50 | 0x0C51 | 0x0C54 | 0x8192) {
        return;
    }
    // SAFETY: GL's contract.
    unsafe { glHint(target, mode) };
}

const GL_SHADER_TYPE: GLenum = 0x8B4F;
const GL_VERTEX_SHADER: GLint = 0x8B31;
const GL_FRAGMENT_SHADER: GLint = 0x8B30;

/// The `#version` directive of a GLSL source: (version, profile word, byte range of the
/// directive line). Only whitespace and comments may precede it.
fn glsl_version(src: &[u8]) -> Option<(u32, &[u8], std::ops::Range<usize>)> {
    let mut i = 0;
    while i < src.len() {
        match src[i] {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'/' if src.get(i + 1) == Some(&b'/') => {
                while i < src.len() && src[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if src.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < src.len() && !(src[i] == b'*' && src[i + 1] == b'/') {
                    i += 1;
                }
                i += 2;
            }
            b'#' => break,
            _ => return None,
        }
    }
    let start = i.min(src.len());
    let end = src[start..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(src.len(), |n| start + n + 1);
    let line = src.get(start + 1..end)?;
    let mut words = line
        .split(|b| b.is_ascii_whitespace())
        .filter(|w| !w.is_empty());
    if words.next() != Some(b"version") {
        return None;
    }
    let version = std::str::from_utf8(words.next()?).ok()?.parse().ok()?;
    Some((version, words.next().unwrap_or(b""), start..end))
}

/// Rewrite a compatibility-profile GLSL source (1.10-1.50, or 3.30-4.10 "compatibility")
/// into 4.1-core-legal GLSL in `out`; false: leave the source alone (GLSL ES, core, or
/// another stage). The rewrite is a preprocessor prelude, not a parser: legacy keywords
/// and texture functions become macros for their core spellings, and gl_FragColor /
/// gl_FragData become outputs at location 0. Fixed-function built-ins (gl_Vertex,
/// gl_ModelViewMatrix, ftransform, gl_TexCoord[], ...) map onto the emulated
/// fixed-function state (glsl.rs).
fn translate_glsl(src: &[u8], stage: GLint, out: &mut Vec<u8>) -> bool {
    let (version, profile, line) = match glsl_version(src) {
        Some(v) => v,
        None => (110, &b""[..], 0..0), // no directive: GLSL 1.10
    };
    let legacy = (110..=150).contains(&version) && profile != b"core";
    let compat = (330..=410).contains(&version) && profile == b"compatibility";
    if !(legacy || compat) || !(stage == GL_VERTEX_SHADER || stage == GL_FRAGMENT_SHADER) {
        return false;
    }
    let has = |word: &[u8]| src.windows(word.len()).any(|w| w == word);
    out.clear();
    out.extend_from_slice(format!("#version {}\n", version.max(330)).as_bytes());
    out.extend_from_slice(if stage == GL_VERTEX_SHADER {
        b"#define attribute in\n#define varying out\n"
    } else {
        b"#define varying in\n"
    });
    out.extend_from_slice(
        b"#define texture1D texture\n#define texture2D texture\n#define texture3D texture\n\
          #define textureCube texture\n#define texture2DProj textureProj\n\
          #define texture2DLod textureLod\n#define texture2DProjLod textureProjLod\n\
          #define textureCubeLod textureLod\n#define shadow2D(s, c) vec4(texture(s, c))\n\
          #define shadow2DProj(s, c) vec4(textureProj(s, c))\n",
    );
    // Declarations go after any #extension directives (which must precede them).
    let body = if line.is_empty() {
        src
    } else {
        &src[line.end..]
    };
    let (mut split, mut pos) = (0, 0);
    for l in body.split_inclusive(|&b| b == b'\n') {
        pos += l.len();
        if l.trim_ascii_start().starts_with(b"#extension") {
            split = pos;
        }
    }
    out.extend_from_slice(&body[..split]);
    if stage == GL_FRAGMENT_SHADER {
        if has(b"gl_FragData") {
            out.extend_from_slice(
                b"layout(location = 0) out vec4 vmm_FragData[8];\n#define gl_FragData vmm_FragData\n",
            );
        } else if has(b"gl_FragColor") {
            out.extend_from_slice(
                b"layout(location = 0) out vec4 vmm_FragColor;\n#define gl_FragColor vmm_FragColor\n",
            );
        }
    }
    glsl::builtins(has, stage == GL_VERTEX_SHADER, out);
    out.extend_from_slice(&body[split..]);
    true
}

extern "C" fn w_shader_source(
    shader: GLuint,
    count: GLsizei,
    strings: *const *const u8,
    lengths: *const GLint,
) {
    let c = match current() {
        Some(c) if !strings.is_null() && count > 0 => c,
        // SAFETY: GL's contract (it reports any error).
        _ => return unsafe { glShaderSource(shader, count, strings, lengths) },
    };
    // Gather the pieces into one source (reused buffers; shader compiles are rare).
    let mut src = std::mem::take(&mut c.shader_src);
    src.clear();
    for i in 0..count as usize {
        // SAFETY: the app passes `count` strings, NUL-terminated unless a length is given.
        unsafe {
            let s = *strings.add(i);
            if s.is_null() {
                continue;
            }
            let len = if lengths.is_null() || *lengths.add(i) < 0 {
                std::ffi::CStr::from_ptr(s.cast()).to_bytes().len()
            } else {
                *lengths.add(i) as usize
            };
            src.extend_from_slice(std::slice::from_raw_parts(s, len));
        }
    }
    let mut stage = 0;
    // SAFETY: GL's contract; a bad name leaves stage 0 (and GL reports it below).
    unsafe { glGetShaderiv(shader, GL_SHADER_TYPE, &mut stage) };
    let mut out = std::mem::take(&mut c.scratch);
    let translated = translate_glsl(&src, stage, &mut out);
    let text = if translated { &out } else { &src };
    let (ptr, len) = (text.as_ptr(), text.len() as GLint);
    // SAFETY: one string of `len` bytes.
    unsafe { glShaderSource(shader, 1, &ptr, &len) };
    if translated
        && DEBUG.load(Ordering::Relaxed)
        && DEBUG_LINES.fetch_add(1, Ordering::Relaxed) < 200
    {
        eprintln!("winemagic glcompat: shader {shader} (stage {stage:#x}) translated to core GLSL");
    }
    c.scratch = out;
    c.shader_src = src;
}

// ---- the completeness stats line's OpenGL counts (OBS1) ----

const GL_COMPILE_STATUS: GLenum = 0x8B81;
const GL_LINK_STATUS: GLenum = 0x8B82;

/// Shader compiles and program links the app made in this process, and how many of them
/// failed (status read after the app's own call).
#[repr(align(128))]
struct GlCounts {
    compiles: std::sync::atomic::AtomicU64,
    compile_fail: std::sync::atomic::AtomicU64,
    links: std::sync::atomic::AtomicU64,
    link_fail: std::sync::atomic::AtomicU64,
}

static GL_COUNTS: GlCounts = GlCounts {
    compiles: std::sync::atomic::AtomicU64::new(0),
    compile_fail: std::sync::atomic::AtomicU64::new(0),
    links: std::sync::atomic::AtomicU64::new(0),
    link_fail: std::sync::atomic::AtomicU64::new(0),
};

/// The stats line's view of [`GL_COUNTS`].
struct GlLine;

impl crate::statline::Counts for GlLine {
    fn keys(&self) -> &'static [&'static str] {
        &["compiles", "compile_fail", "links", "link_fail"]
    }

    fn read(&self, totals: &mut Vec<u64>, _kinds: &mut Vec<(&'static str, u64)>) {
        let c = &GL_COUNTS;
        totals.extend(
            [&c.compiles, &c.compile_fail, &c.links, &c.link_fail]
                .map(|a| a.load(Ordering::Relaxed)),
        );
    }
}

/// Registers the OpenGL stats line once per process (at the first context, so a title that
/// compiles nothing still prints its zero line).
pub(crate) fn stats_register() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // the entry lives as long as the process (its context count is not tracked)
        std::mem::forget(crate::statline::register(
            "gl",
            0,
            std::sync::Arc::new(GlLine),
        ));
    });
}

/// Names below [`TRACKED`] the app compiled (shaders) or linked (programs) whose status nobody
/// has read since: one bit each, so a use checks a program with one relaxed load. Higher names
/// are not tracked, so their failures go uncounted (the failure counts are lower bounds).
const TRACKED: usize = 1 << 16;

struct Pending([std::sync::atomic::AtomicU64; TRACKED / 64]);

impl Pending {
    const fn new() -> Pending {
        Pending([const { std::sync::atomic::AtomicU64::new(0) }; TRACKED / 64])
    }

    fn mark(&self, name: GLuint) {
        if let Some(w) = self.0.get(name as usize / 64) {
            w.fetch_or(1 << (name % 64), Ordering::Relaxed);
        }
    }

    /// Clears `name`'s bit; true when it was set.
    fn take(&self, name: GLuint) -> bool {
        let bit = 1u64 << (name % 64);
        self.0.get(name as usize / 64).is_some_and(|w| {
            w.load(Ordering::Relaxed) & bit != 0 && w.fetch_and(!bit, Ordering::Relaxed) & bit != 0
        })
    }
}

static SHADERS: Pending = Pending::new();
static PROGRAMS: Pending = Pending::new();

/// What GL function `name` resolves to without the stats wrappers: the fixed-function layer's
/// wrapper if it has one (it runs the framework's and tracks the call in a compatibility
/// context), else `framework`.
fn chained<F: Copy>(name: &[u8], framework: F) -> F {
    const { assert!(size_of::<F>() == size_of::<*mut c_void>()) };
    match ffapi::lookup(name) {
        // SAFETY: ffapi's wrapper for name is declared with that GL entry point's signature,
        // which F (a function pointer, pointer-sized as asserted) names.
        Some(p) => unsafe { std::mem::transmute_copy::<*mut c_void, F>(&p) },
        None => framework,
    }
}

/// Runs the app's status query `q` on a local GLint preset to a value no status equals, and
/// copies what the driver wrote to the app's `out`; None when it wrote nothing (a GL error such
/// as an unknown name), the app's memory then untouched. So the app sees exactly the writes the
/// driver would have made, and no GL call of ours is added.
///
/// # Safety
/// `out` is the app's pointer for the query's one GLint (GL's contract for it).
unsafe fn status_query(out: *mut GLint, q: impl FnOnce(*mut GLint)) -> Option<GLint> {
    const UNSET: GLint = GLint::MIN + 0x5EED;
    let mut v = UNSET;
    q(&mut v);
    if v == UNSET {
        return None;
    }
    // SAFETY: per the contract, the GLint the driver would have written (maybe unaligned).
    unsafe { out.write_unaligned(v) };
    Some(v)
}

/// `glCompileShader`: the framework's, counted; the shader's failure is counted when the app
/// itself reads its compile status ([`w_get_shaderiv`]). No status read of ours, which could
/// wait for a compile the driver runs in the background.
extern "C" fn w_compile_shader(shader: GLuint) {
    // SAFETY: GL's contract (it reports any error).
    unsafe { glCompileShader(shader) };
    GL_COUNTS.compiles.fetch_add(1, Ordering::Relaxed);
    SHADERS.mark(shader);
}

/// `glGetShaderiv`: the app's own query; a `GL_COMPILE_STATUS` of a shader compiled since the
/// last one read counts its failure once.
extern "C" fn w_get_shaderiv(shader: GLuint, pname: GLenum, out: *mut GLint) {
    if pname != GL_COMPILE_STATUS || out.is_null() {
        // SAFETY: the app's call, forwarded under GL's contract.
        return unsafe { glGetShaderiv(shader, pname, out) };
    }
    // SAFETY: out is the app's GLint for the status (GL's contract); the query is the app's.
    let v = unsafe { status_query(out, |o| glGetShaderiv(shader, pname, o)) };
    if v.is_some() && SHADERS.take(shader) && v == Some(0) {
        GL_COUNTS.compile_fail.fetch_add(1, Ordering::Relaxed);
    }
}

/// `glLinkProgram`: what it resolved to before (the fixed-function layer's), counted; the
/// link's failure is counted when the app reads its link status ([`w_get_programiv`]) or, if
/// it never does, at the program's first `glUseProgram` ([`w_use_program`]).
extern "C" fn w_link_program(program: GLuint) {
    extern "C" fn framework(program: GLuint) {
        // SAFETY: GL's contract (it reports any error).
        unsafe { glLinkProgram(program) }
    }
    static NEXT: std::sync::OnceLock<extern "C" fn(GLuint)> = std::sync::OnceLock::new();
    NEXT.get_or_init(|| chained(b"glLinkProgram", framework as extern "C" fn(GLuint)))(program);
    GL_COUNTS.links.fetch_add(1, Ordering::Relaxed);
    PROGRAMS.mark(program);
}

/// `glGetProgramiv`: the app's own query; a `GL_LINK_STATUS` of a program linked since the
/// last one read counts its failure once.
extern "C" fn w_get_programiv(program: GLuint, pname: GLenum, out: *mut GLint) {
    if pname != GL_LINK_STATUS || out.is_null() {
        // SAFETY: the app's call, forwarded under GL's contract.
        return unsafe { glGetProgramiv(program, pname, out) };
    }
    // SAFETY: out is the app's GLint for the status (GL's contract); the query is the app's.
    let v = unsafe { status_query(out, |o| glGetProgramiv(program, pname, o)) };
    if v.is_some() && PROGRAMS.take(program) && v == Some(0) {
        GL_COUNTS.link_fail.fetch_add(1, Ordering::Relaxed);
    }
}

/// `glUseProgram`: what it resolved to before (the fixed-function layer's), then, for a
/// program linked and never asked about, its link status read once: using it needs the link
/// complete, so the read waits for nothing the use did not. One relaxed load otherwise.
extern "C" fn w_use_program(program: GLuint) {
    extern "C" fn framework(program: GLuint) {
        #[link(name = "OpenGL", kind = "framework")]
        unsafe extern "C" {
            fn glUseProgram(program: GLuint);
        }
        // SAFETY: GL's contract (it reports any error).
        unsafe { glUseProgram(program) }
    }
    static NEXT: std::sync::OnceLock<extern "C" fn(GLuint)> = std::sync::OnceLock::new();
    NEXT.get_or_init(|| chained(b"glUseProgram", framework as extern "C" fn(GLuint)))(program);
    if program == 0 || !PROGRAMS.take(program) {
        return;
    }
    let mut ok: GLint = 1;
    // SAFETY: glIsProgram takes any name and raises no error; on a program object
    // glGetProgramiv(GL_LINK_STATUS) raises none either; one GLint.
    unsafe {
        if glIsProgram(program) != 0 {
            glGetProgramiv(program, GL_LINK_STATUS, &mut ok);
        }
    }
    if ok == 0 {
        GL_COUNTS.link_fail.fetch_add(1, Ordering::Relaxed);
    }
}

/// `glDeleteShader`: the framework's, then the name's pending bit cleared, so a later shader
/// that reuses the name is not taken for this one (a delete is never on a frame's path).
extern "C" fn w_delete_shader(shader: GLuint) {
    #[link(name = "OpenGL", kind = "framework")]
    unsafe extern "C" {
        fn glDeleteShader(shader: GLuint);
    }
    // SAFETY: the app's call, forwarded under GL's contract.
    unsafe { glDeleteShader(shader) };
    SHADERS.take(shader);
}

/// `glDeleteProgram`: what it resolved to before (the fixed-function layer's), then the name's
/// pending bit cleared.
extern "C" fn w_delete_program(program: GLuint) {
    extern "C" fn framework(program: GLuint) {
        #[link(name = "OpenGL", kind = "framework")]
        unsafe extern "C" {
            fn glDeleteProgram(program: GLuint);
        }
        // SAFETY: GL's contract (it reports any error).
        unsafe { glDeleteProgram(program) }
    }
    static NEXT: std::sync::OnceLock<extern "C" fn(GLuint)> = std::sync::OnceLock::new();
    NEXT.get_or_init(|| chained(b"glDeleteProgram", framework as extern "C" fn(GLuint)))(program);
    PROGRAMS.take(program);
}

/// The stats wrappers, under their core names and the ARB/EXT spellings the layer already
/// resolves to the same core function (glLinkProgramARB and glUseProgramObjectARB reach the
/// fixed-function wrappers; glCompileShaderARB has none and stays the framework's, uncounted),
/// and only while the stats line is on: with `VMMATE_STATS_LINE=0` every name resolves
/// exactly as without OBS1. Ahead of the fixed-function table, whose `glLinkProgram`
/// and `glUseProgram` the wrappers call on.
fn stats_lookup(name: &[u8]) -> Option<*mut c_void> {
    if !crate::statline::enabled() {
        return None;
    }
    Some(match name {
        b"glCompileShader" => w_compile_shader as *mut c_void,
        b"glGetShaderiv" => w_get_shaderiv as *mut c_void,
        b"glLinkProgram" => w_link_program as *mut c_void,
        b"glGetProgramiv" => w_get_programiv as *mut c_void,
        b"glUseProgram" => w_use_program as *mut c_void,
        b"glDeleteShader" => w_delete_shader as *mut c_void,
        b"glDeleteProgram" => w_delete_program as *mut c_void,
        _ => return None,
    })
}

/// The layer's replacement for GL entry point `name` (a NUL-terminated C string), or null
/// for the framework's own.
///
/// # Safety
/// `name` is null or a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_gl_get_proc_address(name: *const u8) -> *mut c_void {
    if name.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: per the contract.
    let name = unsafe { std::ffi::CStr::from_ptr(name.cast()) }.to_bytes();
    let found = lookup(name)
        .or_else(|| stats_lookup(name))
        .or_else(|| ffapi::lookup(name))
        .or_else(|| ffapi::lookup_mesa(name));
    // ARB/EXT names of functions core absorbed unchanged reach the same wrappers (legacy
    // apps use glActiveTextureARB, glBindBufferARB, ...); so do GL_MESA_window_pos's 2/3 forms.
    let base = name
        .strip_suffix(b"ARB")
        .or_else(|| name.strip_suffix(b"EXT"))
        .or_else(|| {
            name.strip_suffix(b"MESA")
                .filter(|b| b.starts_with(b"glWindowPos"))
        })
        .map(|b| {
            if b == b"glUseProgramObject" {
                &b"glUseProgram"[..]
            } else {
                b
            }
        });
    // An ARB/EXT spelling that resolves to its core function's entry also reaches the core
    // name's stats wrapper, so both names are one entry in every state.
    let resolved = found
        .or_else(|| {
            let b = base?;
            let p = lookup(b)
                .or_else(|| ffapi::lookup(b))
                .or_else(|| core_alias(b))?;
            Some(lookup(b).or_else(|| stats_lookup(b)).unwrap_or(p))
        })
        .unwrap_or(std::ptr::null_mut());
    feedback::wrap(name, resolved)
}

/// The framework's core function for an ARB/EXT spelling in `ALIASES`.
fn core_alias(base: &[u8]) -> Option<*mut c_void> {
    if !ALIASES.contains(&base) {
        return None;
    }
    let mut name = [0u8; 64];
    name.get_mut(..base.len())?.copy_from_slice(base);
    // SAFETY: name is NUL-terminated; RTLD_DEFAULT finds the linked framework.
    let p = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr().cast()) };
    (!p.is_null()).then_some(p)
}

/// The current compatibility context's raster position (window x, y), whether it is valid,
/// and the pixel zoom; None for other contexts (core: initial raster position, no zoom).
pub(crate) fn raster() -> Option<([f32; 2], bool, [f32; 2])> {
    current().map(|c| c.ff.raster())
}

fn lookup(name: &[u8]) -> Option<*mut c_void> {
    Some(match name {
        b"glGetIntegerv" => w_get_integerv as *mut c_void,
        b"glDrawPixels" => crate::gl::draw_pixels as *mut c_void,
        b"glCopyPixels" => crate::gl::copy_pixels as *mut c_void,
        b"glReadPixels" => crate::gl::read_pixels as *mut c_void,
        b"glCopyTexImage1D" => crate::gl::copy_tex_image_1d as *mut c_void,
        b"glCopyTexSubImage1D" => crate::gl::copy_tex_sub_image_1d as *mut c_void,
        b"glCopyTexImage2D" => crate::gl::copy_tex_image_2d as *mut c_void,
        b"glCopyTexSubImage2D" => crate::gl::copy_tex_sub_image_2d as *mut c_void,
        b"glCopyTexSubImage3D" => crate::gl::copy_tex_sub_image_3d as *mut c_void,
        b"glBlitFramebuffer" => crate::gl::blit_framebuffer as *mut c_void,
        b"glBeginConditionalRender" => crate::gl::begin_conditional as *mut c_void,
        b"glEndConditionalRender" => crate::gl::end_conditional as *mut c_void,
        b"glGetString" => w_get_string as *mut c_void,
        b"glGetStringi" => w_get_stringi as *mut c_void,
        b"glBindVertexArray" => w_bind_vertex_array as *mut c_void,
        b"glDeleteVertexArrays" => w_delete_vertex_arrays as *mut c_void,
        b"glBindBuffer" => w_bind_buffer as *mut c_void,
        b"glDeleteBuffers" => w_delete_buffers as *mut c_void,
        b"glVertexAttribPointer" => w_vertex_attrib_pointer as *mut c_void,
        b"glVertexAttribIPointer" => w_vertex_attrib_ipointer as *mut c_void,
        b"glEnableVertexAttribArray" => w_enable_vertex_attrib_array as *mut c_void,
        b"glDisableVertexAttribArray" => w_disable_vertex_attrib_array as *mut c_void,
        b"glGetVertexAttribPointerv" => w_get_vertex_attrib_pointerv as *mut c_void,
        b"glDrawArrays" => w_draw_arrays as *mut c_void,
        b"glDrawElements" => w_draw_elements as *mut c_void,
        b"glDrawRangeElements" => w_draw_range_elements as *mut c_void,
        b"glDrawArraysInstanced" => w_draw_arrays_instanced as *mut c_void,
        b"glDrawElementsInstanced" => w_draw_elements_instanced as *mut c_void,
        b"glLineWidth" => w_line_width as *mut c_void,
        b"glShaderSource" => w_shader_source as *mut c_void,
        b"glHint" => w_hint as *mut c_void,
        _ => return None,
    })
}

/// Each test runs natively on the Mac (no Wine) against a real CGL 4.1 core context and
/// calls GL the way Wine does: entry points resolved by name through the layer's table.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::gl::{
        MODE_COMPAT, MODE_CORE, vmm_gl_context_create, vmm_gl_fb_ensure, vmm_gl_make_current,
    };

    unsafe extern "C" {
        fn glCreateShader(ty: GLenum) -> GLuint;
        fn glShaderSource(s: GLuint, n: GLsizei, src: *const *const u8, len: *const GLint);
        fn glCompileShader(s: GLuint);
        fn glGetShaderiv(s: GLuint, pname: GLenum, out: *mut GLint);
        fn glCreateProgram() -> GLuint;
        fn glAttachShader(p: GLuint, s: GLuint);
        fn glBindAttribLocation(p: GLuint, i: GLuint, name: *const u8);
        fn glGetProgramiv(p: GLuint, pname: GLenum, out: *mut GLint);
        fn glViewport(x: GLint, y: GLint, w: GLsizei, h: GLsizei);
        fn glClearColor(r: f32, g: f32, b: f32, a: f32);
        fn glClear(mask: GLbitfield);
        fn glBindFramebuffer(target: GLenum, fb: GLuint);
        fn glReadPixels(x: i32, y: i32, w: i32, h: i32, fmt: GLenum, ty: GLenum, out: *mut c_void);
    }

    pub(super) const W: i32 = 8;
    pub(super) const H: i32 = 8;
    pub(super) const RED: [u8; 4] = [255, 0, 0, 255];
    pub(super) const GREEN: [u8; 4] = [0, 255, 0, 255];
    pub(super) const BLUE: [u8; 4] = [0, 0, 255, 255];
    pub(super) const CLEAR: [u8; 4] = [0, 0, 0, 255];
    pub(super) const TRIANGLES: GLenum = 4;
    pub(super) const FLOAT: GLenum = 0x1406;

    type GetIv = extern "C" fn(GLenum, *mut GLint);
    type AttribPtr = extern "C" fn(GLuint, GLint, GLenum, GLboolean, GLsizei, *const c_void);
    type Enable = extern "C" fn(GLuint);
    type DrawArrays = extern "C" fn(GLenum, GLint, GLsizei);
    type DrawElements = extern "C" fn(GLenum, GLsizei, GLenum, *const c_void);
    type DrawRange = extern "C" fn(GLenum, GLuint, GLuint, GLsizei, GLenum, *const c_void);
    type BindBuffer = extern "C" fn(GLenum, GLuint);
    type BindVao = extern "C" fn(GLuint);

    /// The layer's entry point if it has one, else the framework's: what Wine resolves.
    pub(super) fn gl<T: Copy>(name: &str) -> T {
        let mut n = name.as_bytes().to_vec();
        n.push(0);
        // SAFETY: n is NUL-terminated.
        let mut p = unsafe { vmm_gl_get_proc_address(n.as_ptr()) };
        if p.is_null() {
            // SAFETY: as above; RTLD_DEFAULT finds the framework's symbol.
            p = unsafe { libc::dlsym(libc::RTLD_DEFAULT, n.as_ptr().cast()) };
        }
        assert!(!p.is_null(), "{name}");
        assert_eq!(size_of::<T>(), size_of::<*mut c_void>());
        // SAFETY: T is the matching extern "C" fn pointer type (caller's contract).
        unsafe { std::mem::transmute_copy(&p) }
    }

    /// A current context of `mode` with an 8x8 framebuffer bound, cleared to black, and a
    /// GLSL ES 1.00 program (Luanti's dialect) drawing `pos` (attrib 0) in `col` (attrib 1).
    pub(super) fn setup(mode: i32) -> *mut c_void {
        // SAFETY: fresh context, current on this thread only.
        unsafe {
            let ctx = vmm_gl_context_create(mode, std::ptr::null_mut());
            assert!(!ctx.is_null(), "no accelerated CGL context");
            assert_eq!(vmm_gl_make_current(ctx), 1);
            let mut slot = std::ptr::null_mut();
            let fbo = vmm_gl_fb_ensure(&mut slot, W, H, ctx, 0);
            assert_ne!(fbo, 0);
            glBindFramebuffer(0x8D40, fbo);
            glViewport(0, 0, W, H);
            glClearColor(0.0, 0.0, 0.0, 1.0);
            glClear(0x4000);
            let vs: &[u8] = b"#version 100\nattribute vec2 pos; attribute vec4 col; varying vec4 v;\nvoid main() { gl_Position = vec4(pos, 0.0, 1.0); v = col; }\0";
            let fs: &[u8] = b"#version 100\nprecision mediump float; varying vec4 v;\nvoid main() { gl_FragColor = v; }\0";
            let p = glCreateProgram();
            for (ty, src) in [(0x8B31, vs), (0x8B30, fs)] {
                let s = glCreateShader(ty);
                let ptr = src.as_ptr();
                glShaderSource(s, 1, &ptr, std::ptr::null());
                glCompileShader(s);
                let mut ok = 0;
                glGetShaderiv(s, 0x8B81, &mut ok);
                assert_eq!(ok, 1, "GLSL ES 1.00 shader must compile on 4.1 core");
                glAttachShader(p, s);
            }
            glBindAttribLocation(p, 0, c"pos".as_ptr().cast());
            glBindAttribLocation(p, 1, c"col".as_ptr().cast());
            gl::<extern "C" fn(GLuint)>("glLinkProgram")(p);
            let mut ok = 0;
            glGetProgramiv(p, 0x8B82, &mut ok);
            assert_eq!(ok, 1);
            gl::<extern "C" fn(GLuint)>("glUseProgram")(p);
            ctx
        }
    }

    pub(super) fn teardown(ctx: *mut c_void) {
        // SAFETY: ours, current here.
        unsafe {
            assert_eq!(glGetError(), 0, "GL error left behind");
            vmm_gl_make_current(std::ptr::null_mut());
            crate::gl::vmm_gl_context_destroy(ctx);
        }
    }

    pub(super) fn pixel(x: i32, y: i32) -> [u8; 4] {
        let mut px = [0u8; 4];
        // SAFETY: a context with a framebuffer is current; px holds one RGBA pixel.
        unsafe { glReadPixels(x, y, 1, 1, 0x1908, GL_UNSIGNED_BYTE, px.as_mut_ptr().cast()) };
        px
    }

    /// Left half (x < 4) and right half (x >= 4) colours, checked on every pixel.
    pub(super) fn assert_halves(left: [u8; 4], right: [u8; 4]) {
        for y in 0..H {
            for x in 0..W {
                let want = if x < W / 2 { left } else { right };
                assert_eq!(pixel(x, y), want, "pixel ({x},{y})");
            }
        }
    }

    /// Two triangles covering x in [x0, x1] (clip space), full height.
    fn quad(x0: f32, x1: f32) -> [[f32; 2]; 6] {
        [
            [x0, -1.0],
            [x1, -1.0],
            [x1, 1.0],
            [x0, -1.0],
            [x1, 1.0],
            [x0, 1.0],
        ]
    }

    /// A junk triangle covering everything (blue), then the quad: drawing from `first`
    /// = 3 must skip the junk.
    fn junk_then_quad(x0: f32, x1: f32) -> Vec<[f32; 2]> {
        let mut pos = vec![[-1.0f32, -1.0], [3.0, -1.0], [-1.0, 3.0]];
        pos.extend_from_slice(&quad(x0, x1));
        pos
    }

    /// OBS1: compiles and links are counted, and their failures from the app's own status
    /// queries (once per compile or link) or, for a program never asked about, at its first
    /// glUseProgram; no GL error is left for the app (teardown asserts glGetError() == 0), an
    /// ARB spelling the layer aliases to its core function (glLinkProgramARB,
    /// glUseProgramObjectARB) shares that function's entry while glCompileShaderARB stays the
    /// framework's, an unwritten status leaves the app's value, and
    /// with VMMATE_STATS_LINE=0 nothing is wrapped. Prints the compile and link loops of 200
    /// distinct shaders, statuses read only after both (the background-compile case): run it
    /// once more with VMMATE_STATS_LINE=0 to compare.
    #[test]
    fn compile_and_link_status_are_counted() {
        vmmate_gpulock::gpu_test_guard!();
        let ctx = setup(MODE_CORE);
        let ld = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
        let c = &GL_COUNTS;
        let (c0, cf0, l0, lf0) = (
            ld(&c.compiles),
            ld(&c.compile_fail),
            ld(&c.links),
            ld(&c.link_fail),
        );
        let compile: extern "C" fn(GLuint) = gl("glCompileShader");
        let link: extern "C" fn(GLuint) = gl("glLinkProgram");
        let use_program: extern "C" fn(GLuint) = gl("glUseProgram");
        let shader_iv: extern "C" fn(GLuint, GLenum, *mut GLint) = gl("glGetShaderiv");
        let program_iv: extern "C" fn(GLuint, GLenum, *mut GLint) = gl("glGetProgramiv");
        let delete_shader: extern "C" fn(GLuint) = gl("glDeleteShader");
        let delete_program: extern "C" fn(GLuint) = gl("glDeleteProgram");
        let on = crate::statline::enabled();
        // SAFETY: NUL-terminated names.
        unsafe {
            assert!(vmm_gl_get_proc_address(c"glCompileShaderARB".as_ptr().cast()).is_null());
            for (arb, core) in [
                (c"glLinkProgramARB", c"glLinkProgram"),
                (c"glUseProgramObjectARB", c"glUseProgram"),
            ] {
                let p = vmm_gl_get_proc_address(arb.as_ptr().cast());
                assert_eq!(
                    p,
                    vmm_gl_get_proc_address(core.as_ptr().cast()),
                    "{arb:?} shares its core function's entry"
                );
                let inner = feedback::next_of(core.to_bytes()).unwrap_or(p);
                assert_eq!(inner == ffapi::lookup(core.to_bytes()).unwrap(), !on);
            }
        }
        for name in [
            &b"glCompileShader"[..],
            b"glGetShaderiv",
            b"glGetProgramiv",
            b"glDeleteShader",
        ] {
            assert_eq!(stats_lookup(name).is_some(), on);
        }
        for name in [&b"glLinkProgram"[..], b"glUseProgram", b"glDeleteProgram"] {
            let fixed = ffapi::lookup(name).unwrap();
            let next = chained(name, std::ptr::null_mut::<c_void>());
            assert_eq!(
                next, fixed,
                "the stats wrapper calls on to the fixed-function one"
            );
            assert_eq!(stats_lookup(name).unwrap_or(fixed) == fixed, !on);
        }
        // SAFETY: a current context; NUL-terminated sources; one GLint per status.
        unsafe {
            let shader = |src: &[u8]| {
                let s = glCreateShader(0x8B31);
                let p = src.as_ptr();
                glShaderSource(s, 1, &p, std::ptr::null());
                s
            };
            let program = |s: GLuint| {
                let p = glCreateProgram();
                glAttachShader(p, s);
                p
            };
            let st = |iv: extern "C" fn(GLuint, GLenum, *mut GLint), o: GLuint, pname| {
                let mut v: GLint = 77;
                iv(o, pname, &mut v);
                v
            };
            let good = shader(b"#version 410\nvoid main() { gl_Position = vec4(0.0); }\0");
            let bad = shader(b"#version 410\nvoid main() { gl_Position = nope; }\0");
            compile(good);
            compile(bad);
            compile(0); // not a shader: GL's own error, then glGetError clears it
            assert_eq!(
                glGetError(),
                0x501,
                "the app's own GL_INVALID_VALUE, unchanged"
            );
            assert_eq!(ld(&c.compile_fail), cf0, "no status read of ours");
            assert_eq!(st(shader_iv, bad, GL_COMPILE_STATUS), 0);
            assert_eq!(
                st(shader_iv, bad, GL_COMPILE_STATUS),
                0,
                "a second read counts nothing"
            );
            assert_eq!(st(shader_iv, good, GL_COMPILE_STATUS), 1);
            assert_eq!(
                st(shader_iv, 4_000_000, GL_COMPILE_STATUS),
                77,
                "an unknown name: the app's value stays"
            );
            assert_eq!(
                glGetError(),
                0x501,
                "the app's own error for the unknown name"
            );
            let used = program(bad);
            link(used);
            assert_eq!(ld(&c.link_fail), lf0, "no status read of ours at link");
            use_program(used); // first use: its link status read once
            use_program(used);
            assert_eq!(glGetError(), 0x502, "the app's own GL_INVALID_OPERATION");
            let asked = program(bad);
            link(asked);
            assert_eq!(st(program_iv, asked, GL_LINK_STATUS), 0);
            use_program(asked);
            assert_eq!(glGetError(), 0x502, "the app's own GL_INVALID_OPERATION");
            use_program(0);
            // a delete forgets a name compiled or linked and never asked about
            let gone = shader(b"#version 410\nvoid main() { gl_Position = nope; }\0");
            compile(gone);
            let dropped = program(gone);
            link(dropped);
            delete_program(dropped);
            delete_shader(gone);
            if on {
                assert!(
                    !SHADERS.take(gone) && !PROGRAMS.take(dropped),
                    "bits cleared on delete"
                );
            }
            let sources: Vec<Vec<u8>> = (0..200)
                .map(|i| format!("#version 410\nvoid main() {{ gl_Position = vec4({i}.0); }}\0"))
                .map(String::into_bytes)
                .collect();
            let shaders: Vec<GLuint> = sources.iter().map(|s| shader(s)).collect();
            let t0 = std::time::Instant::now();
            for &s in &shaders {
                compile(s);
            }
            let compiled = t0.elapsed();
            let programs: Vec<GLuint> = shaders.iter().map(|&s| program(s)).collect();
            let t0 = std::time::Instant::now();
            for &p in &programs {
                link(p);
            }
            let linked = t0.elapsed();
            let t0 = std::time::Instant::now();
            for (&s, &p) in shaders.iter().zip(&programs) {
                assert_eq!(st(shader_iv, s, GL_COMPILE_STATUS), 1);
                assert_eq!(st(program_iv, p, GL_LINK_STATUS), 1);
            }
            let queried = t0.elapsed();
            eprintln!(
                "glcompat stats ({}): 200 distinct shaders: compile loop {:.0} us, link loop {:.0} us, statuses after {:.0} us",
                if on { "on" } else { "VMMATE_STATS_LINE=0" },
                compiled.as_secs_f64() * 1e6,
                linked.as_secs_f64() * 1e6,
                queried.as_secs_f64() * 1e6
            );
        }
        if on {
            // other tests compile and link through the wrappers at the same time (all succeed)
            assert!(ld(&c.compiles) - c0 >= 204);
            assert_eq!(ld(&c.compile_fail) - cf0, 1);
            assert!(ld(&c.links) - l0 >= 203);
            assert_eq!(ld(&c.link_fail) - lf0, 2);
        }
        teardown(ctx);
    }

    #[test]
    fn reports_a_compatibility_profile() {
        vmmate_gpulock::gpu_test_guard!();
        let ctx = setup(MODE_COMPAT);
        let get: GetIv = gl("glGetIntegerv");
        let mut v = -1;
        get(GL_CONTEXT_PROFILE_MASK, &mut v);
        assert_eq!(v, GL_CONTEXT_COMPATIBILITY_PROFILE_BIT);
        get(GL_CONTEXT_FLAGS, &mut v);
        assert_eq!(v & GL_CONTEXT_FLAG_FORWARD_COMPATIBLE_BIT, 0);
        get(GL_VERTEX_ARRAY_BINDING, &mut v);
        assert_eq!(v, 0, "the default vertex array looks like array 0");
        let (mut n, mut real) = (0, 0);
        get(GL_NUM_EXTENSIONS, &mut n);
        // SAFETY: context current.
        unsafe { glGetIntegerv(GL_NUM_EXTENSIONS, &mut real) };
        assert!(n > real, "legacy extensions and GL_ARB_compatibility added");
        let stri: extern "C" fn(GLenum, GLuint) -> *const u8 = gl("glGetStringi");
        // SAFETY: GL returns NUL-terminated strings.
        let last =
            unsafe { std::ffi::CStr::from_ptr(stri(GL_EXTENSIONS, (n - 1) as GLuint).cast()) };
        assert_eq!(last.to_bytes(), b"GL_ARB_compatibility");
        let gets: extern "C" fn(GLenum) -> *const u8 = gl("glGetString");
        // SAFETY: as above.
        let all = unsafe { std::ffi::CStr::from_ptr(gets(GL_EXTENSIONS).cast()) };
        let all = all.to_str().unwrap();
        assert!(all.split(' ').any(|e| e == "GL_ARB_compatibility"));
        assert_eq!(all.split(' ').count(), n as usize);
        // Wide lines are accepted (drawn 1 pixel wide for now), not an error; so are the
        // fixed-function hints (Luanti sets GL_GENERATE_MIPMAP_HINT).
        let lw: extern "C" fn(f32) = gl("glLineWidth");
        lw(3.0);
        let hint: extern "C" fn(GLenum, GLenum) = gl("glHint");
        hint(0x8192, 0x1100);
        hint(0x0C50, 0x1102);
        teardown(ctx);
    }

    #[test]
    fn core_contexts_pass_through() {
        vmmate_gpulock::gpu_test_guard!();
        let ctx = setup(MODE_CORE);
        let get: GetIv = gl("glGetIntegerv");
        let mut v = -1;
        get(GL_CONTEXT_PROFILE_MASK, &mut v);
        assert_eq!(v, 1, "core stays core");
        // Client memory is still an error in core: nothing is recorded.
        let ptr: AttribPtr = gl("glVertexAttribPointer");
        let pos = quad(-1.0, 0.0);
        ptr(0, 2, FLOAT, 0, 0, pos.as_ptr().cast());
        // SAFETY: context current.
        assert_eq!(unsafe { glGetError() }, 0x502);
        teardown(ctx);
    }

    #[test]
    fn draw_arrays_from_client_memory_with_first() {
        vmmate_gpulock::gpu_test_guard!();
        let ctx = setup(MODE_COMPAT);
        let (ptr, en, draw): (AttribPtr, Enable, DrawArrays) = (
            gl("glVertexAttribPointer"),
            gl("glEnableVertexAttribArray"),
            gl("glDrawArrays"),
        );
        let pos = junk_then_quad(-1.0, 0.0);
        let col: Vec<[u8; 4]> = (0..pos.len())
            .map(|i| if i < 3 { BLUE } else { RED })
            .collect();
        ptr(0, 2, FLOAT, 0, 0, pos.as_ptr().cast());
        ptr(1, 4, GL_UNSIGNED_BYTE, 1, 0, col.as_ptr().cast());
        en(0);
        en(1);
        draw(TRIANGLES, 3, 6);
        assert_halves(RED, CLEAR);
        // The app reads back its own pointer.
        let getp: extern "C" fn(GLuint, GLenum, *mut *mut c_void) = gl("glGetVertexAttribPointerv");
        let mut back = std::ptr::null_mut();
        getp(1, GL_VERTEX_ATTRIB_ARRAY_POINTER, &mut back);
        assert_eq!(back as usize, col.as_ptr() as usize);
        teardown(ctx);
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Vertex {
        pos: [f32; 2],
        col: [u8; 4],
    }

    #[test]
    fn draw_elements_interleaved_client_indices_above_zero() {
        vmmate_gpulock::gpu_test_guard!();
        let ctx = setup(MODE_COMPAT);
        let (ptr, en, draw): (AttribPtr, Enable, DrawElements) = (
            gl("glVertexAttribPointer"),
            gl("glEnableVertexAttribArray"),
            gl("glDrawElements"),
        );
        // Vertices 0..4: junk; 4..8: the right-half quad in green. Indices start at 4, so
        // the copied range starts there (base-vertex path).
        let junk = Vertex {
            pos: [0.0, 0.0],
            col: BLUE,
        };
        let v = |x: f32, y: f32| Vertex {
            pos: [x, y],
            col: GREEN,
        };
        let verts = [
            junk,
            junk,
            junk,
            junk,
            v(0.0, -1.0),
            v(1.0, -1.0),
            v(1.0, 1.0),
            v(0.0, 1.0),
        ];
        let idx: [u16; 6] = [4, 5, 6, 4, 6, 7];
        let stride = size_of::<Vertex>() as GLsizei;
        ptr(0, 2, FLOAT, 0, stride, verts[0].pos.as_ptr().cast());
        ptr(
            1,
            4,
            GL_UNSIGNED_BYTE,
            1,
            stride,
            verts[0].col.as_ptr().cast(),
        );
        en(0);
        en(1);
        draw(TRIANGLES, 6, GL_UNSIGNED_SHORT, idx.as_ptr().cast());
        assert_halves(CLEAR, GREEN);
        // The element binding the app sees is still 0.
        let get: GetIv = gl("glGetIntegerv");
        let mut eb = -1;
        get(0x8895, &mut eb);
        assert_eq!(eb, 0);
        teardown(ctx);
    }

    #[test]
    fn draw_range_elements_with_ubyte_indices() {
        vmmate_gpulock::gpu_test_guard!();
        let ctx = setup(MODE_COMPAT);
        let (ptr, en, draw): (AttribPtr, Enable, DrawRange) = (
            gl("glVertexAttribPointer"),
            gl("glEnableVertexAttribArray"),
            gl("glDrawRangeElements"),
        );
        let pos = [[0.0f32, -1.0], [1.0, -1.0], [1.0, 1.0], [0.0, 1.0]];
        let col = [BLUE; 4];
        let idx: [u8; 6] = [0, 1, 2, 0, 2, 3];
        ptr(0, 2, FLOAT, 0, 0, pos.as_ptr().cast());
        ptr(1, 4, GL_UNSIGNED_BYTE, 1, 0, col.as_ptr().cast());
        en(0);
        en(1);
        draw(TRIANGLES, 0, 3, 6, GL_UNSIGNED_BYTE, idx.as_ptr().cast());
        assert_halves(CLEAR, BLUE);
        teardown(ctx);
    }

    /// 0 A.D.'s instancing: glad loads glDrawArraysInstancedARB only when
    /// GL_ARB_draw_instanced is listed; both ARB draws reach the wrappers and draw from
    /// buffers with a per-instance colour; from client memory they are skipped, not a crash.
    #[test]
    fn instanced_arb_draws_from_buffers_and_listed_extensions() {
        vmmate_gpulock::gpu_test_guard!();
        let ctx = setup(MODE_COMPAT);
        let gets: extern "C" fn(GLenum) -> *const u8 = gl("glGetString");
        // SAFETY: GL returns a NUL-terminated string.
        let all = unsafe { std::ffi::CStr::from_ptr(gets(GL_EXTENSIONS).cast()) };
        let all = all.to_str().unwrap();
        for e in [
            "GL_ARB_draw_instanced",
            "GL_EXT_draw_range_elements",
            "GL_ARB_compatibility",
        ] {
            assert!(all.split(' ').any(|x| x == e), "{e} listed");
        }
        let (ptr, en, bind): (AttribPtr, Enable, BindBuffer) = (
            gl("glVertexAttribPointer"),
            gl("glEnableVertexAttribArray"),
            gl("glBindBuffer"),
        );
        let div: extern "C" fn(GLuint, GLuint) = gl("glVertexAttribDivisorARB");
        type DrawInst = extern "C" fn(GLenum, GLint, GLsizei, GLsizei);
        type DrawElemInst = extern "C" fn(GLenum, GLsizei, GLenum, *const c_void, GLsizei);
        let dai: DrawInst = gl("glDrawArraysInstancedARB");
        let dei: DrawElemInst = gl("glDrawElementsInstancedARB");
        assert_eq!(
            dai as usize,
            gl::<DrawInst>("glDrawArraysInstanced") as usize,
            "ARB name shares core entry"
        );
        assert_eq!(
            dei as usize,
            gl::<DrawElemInst>("glDrawElementsInstanced") as usize,
            "ARB name shares core entry"
        );
        assert_eq!(
            feedback::next_of(b"glDrawArraysInstanced").map_or(dai as usize, |p| p as usize),
            w_draw_arrays_instanced as *const () as usize,
            "ARB name -> wrapper"
        );
        assert_eq!(
            feedback::next_of(b"glDrawElementsInstanced").map_or(dei as usize, |p| p as usize),
            w_draw_elements_instanced as *const () as usize,
            "ARB name -> wrapper"
        );
        let pos = quad(-1.0, 0.0);
        let cols = [RED, GREEN];
        let (mut vbo, mut cbo) = (0, 0);
        // SAFETY: context current; sizes match the data.
        unsafe {
            glGenBuffers(1, &mut vbo);
            bind(GL_ARRAY_BUFFER, vbo);
            glBufferData(GL_ARRAY_BUFFER, 48, pos.as_ptr().cast(), 0x88E4);
            ptr(0, 2, FLOAT, 0, 0, std::ptr::null());
            glGenBuffers(1, &mut cbo);
            bind(GL_ARRAY_BUFFER, cbo);
            glBufferData(GL_ARRAY_BUFFER, 8, cols.as_ptr().cast(), 0x88E4);
            ptr(1, 4, GL_UNSIGNED_BYTE, 1, 0, std::ptr::null());
            bind(GL_ARRAY_BUFFER, 0);
        }
        en(0);
        en(1);
        div(1, 1);
        // one instance: colour 0 (red) on the left half
        dai(TRIANGLES, 0, 6, 1);
        assert_halves(RED, CLEAR);
        // indexed, two instances at the same place: the last (green) wins
        // SAFETY: context current.
        unsafe { glClear(0x4000) };
        let idx: [u16; 6] = [0, 1, 2, 3, 4, 5];
        let mut ebo = 0;
        // SAFETY: as above.
        unsafe {
            glGenBuffers(1, &mut ebo);
            bind(GL_ELEMENT_ARRAY_BUFFER, ebo);
            glBufferData(GL_ELEMENT_ARRAY_BUFFER, 12, idx.as_ptr().cast(), 0x88E4);
        }
        dei(TRIANGLES, 6, GL_UNSIGNED_SHORT, std::ptr::null(), 2);
        assert_halves(GREEN, CLEAR);
        // colours from client memory: skipped (core would reject it), nothing drawn
        // SAFETY: as above.
        unsafe { glClear(0x4000) };
        ptr(1, 4, GL_UNSIGNED_BYTE, 1, 0, cols.as_ptr().cast());
        dai(TRIANGLES, 0, 6, 1);
        assert_halves(CLEAR, CLEAR);
        div(1, 0);
        teardown(ctx);
    }

    #[test]
    fn mixed_buffer_and_client_attributes_and_buffer_indices() {
        vmmate_gpulock::gpu_test_guard!();
        let ctx = setup(MODE_COMPAT);
        let (ptr, en, bind): (AttribPtr, Enable, BindBuffer) = (
            gl("glVertexAttribPointer"),
            gl("glEnableVertexAttribArray"),
            gl("glBindBuffer"),
        );
        let (da, de): (DrawArrays, DrawElements) = (gl("glDrawArrays"), gl("glDrawElements"));
        // Positions in a real buffer, colours in client memory.
        let pos = junk_then_quad(-1.0, 0.0);
        let mut vbo = 0;
        // SAFETY: context current; sizes match the data.
        unsafe {
            glGenBuffers(1, &mut vbo);
            bind(GL_ARRAY_BUFFER, vbo);
            glBufferData(
                GL_ARRAY_BUFFER,
                (pos.len() * 8) as GLsizeiptr,
                pos.as_ptr().cast(),
                0x88E4,
            );
        }
        ptr(0, 2, FLOAT, 0, 0, std::ptr::null());
        bind(GL_ARRAY_BUFFER, 0);
        let col: Vec<[u8; 4]> = (0..pos.len())
            .map(|i| if i < 3 { BLUE } else { RED })
            .collect();
        ptr(1, 4, GL_UNSIGNED_BYTE, 1, 0, col.as_ptr().cast());
        en(0);
        en(1);
        da(TRIANGLES, 3, 6);
        assert_halves(RED, CLEAR);
        // The same quad through indices in an element buffer (read back to find the
        // client vertex range).
        // SAFETY: context current.
        unsafe { glClear(0x4000) };
        let idx: [u32; 6] = [3, 4, 5, 6, 7, 8];
        let mut ebo = 0;
        // SAFETY: as above.
        unsafe {
            glGenBuffers(1, &mut ebo);
            bind(GL_ELEMENT_ARRAY_BUFFER, ebo);
            glBufferData(GL_ELEMENT_ARRAY_BUFFER, 24, idx.as_ptr().cast(), 0x88E4);
        }
        de(TRIANGLES, 6, GL_UNSIGNED_INT, std::ptr::null());
        assert_halves(RED, CLEAR);
        // The app's array-buffer binding survived the uploads.
        let get: GetIv = gl("glGetIntegerv");
        let mut ab = -1;
        get(0x8894, &mut ab);
        assert_eq!(ab, 0);
        teardown(ctx);
    }

    #[test]
    fn app_vertex_arrays_and_back_to_array_zero() {
        vmmate_gpulock::gpu_test_guard!();
        let ctx = setup(MODE_COMPAT);
        let (ptr, en, draw, bindv): (AttribPtr, Enable, DrawArrays, BindVao) = (
            gl("glVertexAttribPointer"),
            gl("glEnableVertexAttribArray"),
            gl("glDrawArrays"),
            gl("glBindVertexArray"),
        );
        let get: GetIv = gl("glGetIntegerv");
        let mut vao = 0;
        // SAFETY: context current.
        unsafe { glGenVertexArrays(1, &mut vao) };
        bindv(vao);
        let mut v = 0;
        get(GL_VERTEX_ARRAY_BINDING, &mut v);
        assert_eq!(v as GLuint, vao);
        // Client memory inside an app array is an error in compatibility profiles too.
        let pos = quad(0.0, 1.0);
        ptr(0, 2, FLOAT, 0, 0, pos.as_ptr().cast());
        // SAFETY: context current.
        assert_eq!(unsafe { glGetError() }, 0x502);
        // Deleting the bound array falls back to array 0, where client memory works.
        let del: extern "C" fn(GLsizei, *const GLuint) = gl("glDeleteVertexArrays");
        del(1, &vao);
        get(GL_VERTEX_ARRAY_BINDING, &mut v);
        assert_eq!(v, 0);
        let col = [GREEN; 6];
        ptr(0, 2, FLOAT, 0, 0, pos.as_ptr().cast());
        ptr(1, 4, GL_UNSIGNED_BYTE, 1, 0, col.as_ptr().cast());
        en(0);
        en(1);
        draw(TRIANGLES, 0, 6);
        assert_halves(CLEAR, GREEN);
        teardown(ctx);
    }

    #[test]
    fn stream_buffer_wraps_and_grows() {
        vmmate_gpulock::gpu_test_guard!();
        let ctx = setup(MODE_COMPAT);
        let (ptr, en, draw): (AttribPtr, Enable, DrawArrays) = (
            gl("glVertexAttribPointer"),
            gl("glEnableVertexAttribArray"),
            gl("glDrawArrays"),
        );
        // 3 MB per draw (> the 1 MB initial ring): degenerate padding, then the quad.
        let n = 3 * 1024 * 1024 / 12 / 3 * 3; // whole triangles
        let mut pos = vec![[0.0f32, 0.0]; n];
        let mut col = vec![BLUE; n];
        pos.extend_from_slice(&quad(-1.0, 0.0));
        col.extend_from_slice(&[RED; 6]);
        en(0);
        en(1);
        for i in 0..5 {
            // Alternate colours so a stale copy would show.
            let c = if i % 2 == 0 { GREEN } else { RED };
            col[n..].fill(c);
            ptr(0, 2, FLOAT, 0, 0, pos.as_ptr().cast());
            ptr(1, 4, GL_UNSIGNED_BYTE, 1, 0, col.as_ptr().cast());
            draw(TRIANGLES, 0, pos.len() as GLsizei);
            assert_halves(c, CLEAR);
        }
        // Many small draws after the big ones cycle through the grown ring.
        for i in 0..2000 {
            let c = if i % 2 == 0 { GREEN } else { BLUE };
            col[n..].fill(c);
            draw(TRIANGLES, n as GLint, 6);
        }
        assert_halves(BLUE, CLEAR);
        teardown(ctx);
    }

    /// Compile and link through the layer's glShaderSource; `Err(log)` on failure.
    pub(super) fn program(vs: &str, fs: &str) -> Result<GLuint, String> {
        unsafe extern "C" {
            fn glGetShaderInfoLog(s: GLuint, max: GLsizei, len: *mut GLsizei, log: *mut u8);
        }
        let source: extern "C" fn(GLuint, GLsizei, *const *const u8, *const GLint) =
            gl("glShaderSource");
        // SAFETY: a context is current; strings outlive the calls.
        unsafe {
            let p = glCreateProgram();
            for (ty, src) in [(0x8B31, vs), (0x8B30, fs)] {
                let s = glCreateShader(ty);
                // Two pieces with explicit lengths, as some apps pass them.
                let (a, b) = src.split_at(src.len() / 2);
                let ptrs = [a.as_ptr(), b.as_ptr()];
                let lens = [a.len() as GLint, b.len() as GLint];
                source(s, 2, ptrs.as_ptr(), lens.as_ptr());
                glCompileShader(s);
                let mut ok = 0;
                glGetShaderiv(s, 0x8B81, &mut ok);
                if ok != 1 {
                    let mut log = vec![0u8; 4096];
                    let mut n = 0;
                    glGetShaderInfoLog(s, 4096, &mut n, log.as_mut_ptr());
                    return Err(String::from_utf8_lossy(&log[..n as usize]).into_owned());
                }
                glAttachShader(p, s);
            }
            glBindAttribLocation(p, 0, c"pos".as_ptr().cast());
            gl::<extern "C" fn(GLuint)>("glLinkProgram")(p);
            let mut ok = 0;
            glGetProgramiv(p, 0x8B82, &mut ok);
            if ok != 1 {
                return Err("link failed".into());
            }
            gl::<extern "C" fn(GLuint)>("glUseProgram")(p);
            Ok(p)
        }
    }

    /// Draw the left-half quad with the current program from client memory.
    fn draw_left_quad() {
        let (ptr, en, draw): (AttribPtr, Enable, DrawArrays) = (
            gl("glVertexAttribPointer"),
            gl("glEnableVertexAttribArray"),
            gl("glDrawArrays"),
        );
        let pos = quad(-1.0, 0.0);
        ptr(0, 2, FLOAT, 0, 0, pos.as_ptr().cast());
        en(0);
        draw(TRIANGLES, 0, 6);
    }

    #[test]
    fn legacy_glsl_120_with_texture2d_and_frag_color() {
        vmmate_gpulock::gpu_test_guard!();
        unsafe extern "C" {
            fn glGenTextures(n: GLsizei, ids: *mut GLuint);
            fn glBindTexture(target: GLenum, id: GLuint);
            fn glTexParameteri(target: GLenum, pname: GLenum, v: GLint);
            fn glTexImage2D(
                t: GLenum,
                level: GLint,
                ifmt: GLint,
                w: GLsizei,
                h: GLsizei,
                border: GLint,
                fmt: GLenum,
                ty: GLenum,
                data: *const c_void,
            );
        }
        let ctx = setup(MODE_COMPAT);
        // SAFETY: context current; one RGBA texel.
        unsafe {
            let mut t = 0;
            glGenTextures(1, &mut t);
            glBindTexture(0x0DE1, t);
            glTexParameteri(0x0DE1, 0x2801, 0x2600); // MIN_FILTER NEAREST
            glTexImage2D(
                0x0DE1,
                0,
                0x8058,
                1,
                1,
                0,
                0x1908,
                GL_UNSIGNED_BYTE,
                GREEN.as_ptr().cast(),
            );
        }
        let vs = "#version 120\nattribute vec2 pos; varying vec2 uv;\n\
                  void main() { uv = vec2(0.5); gl_Position = vec4(pos, 0.0, 1.0); }\n";
        let fs = "#version 120\nuniform sampler2D tex; varying vec2 uv;\n\
                  void main() { gl_FragColor = texture2D(tex, uv); }\n";
        program(vs, fs).unwrap();
        draw_left_quad();
        assert_halves(GREEN, CLEAR);
        teardown(ctx);
    }

    #[test]
    fn glsl_150_like_luanti_with_extension_and_frag_data() {
        vmmate_gpulock::gpu_test_guard!();
        let ctx = setup(MODE_COMPAT);
        // Luanti's shape: #version 150, macros that expand to `attribute`, precision
        // qualifiers, gl_FragData; plus an #extension line before the body.
        let vs = "#version 150\n#extension GL_ARB_explicit_attrib_location : enable\n\
                  #define ATTRIBUTE_(n) attribute\n#define VARYING_ out\n\
                  ATTRIBUTE_(0) highp vec4 pos;\nVARYING_ lowp vec4 c;\n\
                  void main() { c = vec4(0.0, 0.0, 1.0, 1.0); gl_Position = pos; }\n";
        let fs = "// a comment first\n#version 150\n#define VARYING_ in\nVARYING_ lowp vec4 c;\n\
                  void main() { gl_FragData[0] = c; }\n";
        program(vs, fs).unwrap();
        // A vec2 position: z = 0, w = 1 by default, as in GL.
        draw_left_quad();
        assert_halves(BLUE, CLEAR);
        teardown(ctx);
    }

    #[test]
    fn glsl_without_version_is_110() {
        vmmate_gpulock::gpu_test_guard!();
        let ctx = setup(MODE_COMPAT);
        let vs = "attribute vec2 pos;\nvoid main() { gl_Position = vec4(pos, 0.0, 1.0); }\n";
        let fs = "void main() { gl_FragColor = vec4(1.0, 0.0, 0.0, 1.0); }\n";
        program(vs, fs).unwrap();
        draw_left_quad();
        assert_halves(RED, CLEAR);
        teardown(ctx);
    }

    #[test]
    fn glsl_translation_leaves_es_and_core_alone() {
        vmmate_gpulock::gpu_test_guard!();
        let mut out = Vec::new();
        for src in [
            "#version 100\nvoid main() {}",
            "#version 150 core\nvoid main() {}",
            "#version 330\nvoid main() {}",
            "#version 410\nvoid main() {}",
        ] {
            assert!(
                !translate_glsl(src.as_bytes(), GL_VERTEX_SHADER, &mut out),
                "{src}"
            );
        }
        assert!(
            !translate_glsl(b"#version 120\n", 0x8DD9, &mut out),
            "geometry"
        );
        assert!(translate_glsl(
            b"#version 330 compatibility\n",
            GL_VERTEX_SHADER,
            &mut out
        ));
        assert!(out.starts_with(b"#version 330\n"));
        assert!(translate_glsl(
            b"  /* c */ #version 130\nx",
            GL_FRAGMENT_SHADER,
            &mut out
        ));
        assert!(out.starts_with(b"#version 330\n#define varying in\n"));
        assert!(out.ends_with(b"\nx"));
        // Core contexts never translate.
        let ctx = setup(MODE_CORE);
        assert!(
            program(
                "#version 120\nvoid main() {}",
                "#version 120\nvoid main() {}"
            )
            .is_err()
        );
        teardown(ctx);
    }
}
