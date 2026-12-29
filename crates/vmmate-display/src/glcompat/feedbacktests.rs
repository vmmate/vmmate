//! Pure tracker and live-CGL tests for depth-texture feedback barriers (`feedback.rs`).

use std::sync::atomic::AtomicPtr;

use super::feedback::{Feedback, barriers_now, bind_slot};
use super::tests::{gl, teardown};
use super::*;
use crate::gl::{MODE_COMPAT, MODE_CORE, vmm_gl_context_create, vmm_gl_make_current};

const GL_TEXTURE_2D: GLenum = 0x0DE1;
const GL_TEXTURE_RECTANGLE: GLenum = 0x84F5;
const GL_TEXTURE0: GLenum = 0x84C0;
const GL_FRAMEBUFFER: GLenum = 0x8D40;
const GL_READ_FRAMEBUFFER: GLenum = 0x8CA8;
const GL_DRAW_FRAMEBUFFER: GLenum = 0x8CA9;
const GL_RENDERBUFFER: GLenum = 0x8D41;
const GL_FRAMEBUFFER_COMPLETE: GLenum = 0x8CD5;
const GL_COLOR_ATTACHMENT0: GLenum = 0x8CE0;
const GL_COLOR_ATTACHMENT1: GLenum = 0x8CE1;
const GL_DEPTH_STENCIL_ATTACHMENT: GLenum = 0x821A;
const GL_RGBA: GLenum = 0x1908;
const GL_RGB: GLenum = 0x1907;
const GL_RGBA8: GLenum = 0x8058;
const GL_RGBA16F: GLenum = 0x881A;
const GL_RGBA32F: GLenum = 0x8814;
const GL_R11F_G11F_B10F: GLenum = 0x8C3A;
const GL_DEPTH24_STENCIL8: GLenum = 0x88F0;
const GL_DEPTH_STENCIL: GLenum = 0x84F9;
const GL_UNSIGNED_INT_24_8: GLenum = 0x84FA;
const GL_FLOAT: GLenum = 0x1406;
const GL_NEAREST: GLint = 0x2600;
const GL_TEXTURE_MIN_FILTER: GLenum = 0x2801;
const GL_TEXTURE_MAG_FILTER: GLenum = 0x2800;
const GL_DEPTH_TEST: GLenum = 0x0B71;
const GL_BLEND: GLenum = 0x0BE2;
const GL_LEQUAL: GLenum = 0x0203;
const GL_ALWAYS: GLenum = 0x0207;
const GL_ONE: GLenum = 1;
const GL_ONE_MINUS_SRC_ALPHA: GLenum = 0x0303;
const GL_COLOR: GLenum = 0x1800;
const GL_COLOR_BUFFER_BIT: GLbitfield = 0x4000;
const GL_DEPTH_BUFFER_BIT: GLbitfield = 0x0100;
const GL_STENCIL_BUFFER_BIT: GLbitfield = 0x0400;
const GL_TRIANGLES: GLenum = 4;
const GL_TRIANGLE_STRIP: GLenum = 5;

// ---- 1. Pure tracker tests (no GL) ----

#[test]
fn tracker_read_to_write_barrier() {
    let mut fb = Feedback::new();
    fb.on_bind_framebuffer(GL_FRAMEBUFFER, 1);
    assert!(!fb.on_draw(true, false));
    assert!(fb.on_draw(false, true));
    assert_eq!(fb.barriers(), 1);
    // Repeated writes in the same pass need no further barrier.
    assert!(!fb.on_draw(false, true));
    assert_eq!(fb.barriers(), 1);
}

#[test]
fn tracker_write_to_read_barrier() {
    let mut fb = Feedback::new();
    fb.on_bind_framebuffer(GL_FRAMEBUFFER, 1);
    assert!(!fb.on_draw(false, true));
    assert!(fb.on_draw(true, false));
    assert_eq!(fb.barriers(), 1);
    // Repeated reads need no further barrier.
    assert!(!fb.on_draw(true, false));
    assert_eq!(fb.barriers(), 1);
}

#[test]
fn tracker_read_write_read_gives_two_barriers() {
    let mut fb = Feedback::new();
    fb.on_bind_framebuffer(GL_FRAMEBUFFER, 1);
    assert!(!fb.on_draw(true, false));
    // A draw touching neither leaves prev and accumulated flags unchanged.
    assert!(!fb.on_draw(false, false));
    assert!(fb.on_draw(false, true));
    assert!(!fb.on_draw(false, false));
    assert!(fb.on_draw(true, false));
    assert_eq!(fb.barriers(), 2);
}

#[test]
fn tracker_repeated_sample_and_write_draws_give_none_after_first() {
    let mut fb = Feedback::new();
    fb.on_bind_framebuffer(GL_FRAMEBUFFER, 1);
    // Fresh pass: first sample+write has nothing to synchronize against.
    assert!(!fb.on_draw(true, true));
    assert!(!fb.on_draw(true, true));
    assert!(!fb.on_draw(true, true));
    assert_eq!(fb.barriers(), 0);

    // After a read-only draw: transition to sample+write emits one barrier, then none.
    fb.on_bind_framebuffer(GL_FRAMEBUFFER, 2);
    assert!(!fb.on_draw(true, false));
    assert!(fb.on_draw(true, true));
    assert!(!fb.on_draw(true, true));
    assert!(!fb.on_draw(true, true));
    assert_eq!(fb.barriers(), 1);

    // After a write-only draw: transition to sample+write emits one barrier, then none.
    fb.on_bind_framebuffer(GL_FRAMEBUFFER, 3);
    assert!(!fb.on_draw(false, true));
    assert!(fb.on_draw(true, true));
    assert!(!fb.on_draw(true, true));
    assert_eq!(fb.barriers(), 2);
}

#[test]
fn tracker_changing_draw_fbo_resets_pass() {
    let mut fb = Feedback::new();
    fb.on_bind_framebuffer(GL_FRAMEBUFFER, 1);
    assert!(!fb.on_draw(true, false));
    // Binding GL_READ_FRAMEBUFFER must not affect draw_fbo.
    fb.on_bind_framebuffer(GL_READ_FRAMEBUFFER, 9);
    assert_eq!(fb.draw_fbo(), 1);
    // Binding a different draw FBO resets the pass so write needs no barrier.
    fb.on_bind_framebuffer(GL_DRAW_FRAMEBUFFER, 2);
    assert_eq!(fb.draw_fbo(), 2);
    assert!(!fb.on_draw(false, true));
    assert_eq!(fb.barriers(), 0);
    // Deleting the current draw FBO resets draw_fbo to 0.
    fb.on_delete_framebuffers(&[2]);
    assert_eq!(fb.draw_fbo(), 0);
}

#[test]
fn tracker_bind_unbind_delete_and_two_units_keep_d_units_right() {
    let mut fb = Feedback::new();
    fb.set_depth_tex(42);
    assert_eq!(fb.d_units(), 0);

    // Bind D on unit 0 (2D), rebind same slot (idempotent), then unit 1 (2D and RECT).
    fb.on_active_texture(GL_TEXTURE0);
    fb.on_bind_texture(GL_TEXTURE_2D, 42);
    assert_eq!(fb.d_units(), 1);
    fb.on_bind_texture(GL_TEXTURE_2D, 42);
    assert_eq!(fb.d_units(), 1);

    fb.on_active_texture(GL_TEXTURE0 + 1);
    fb.on_bind_texture(GL_TEXTURE_2D, 42);
    assert_eq!(fb.d_units(), 2);
    fb.on_bind_texture(GL_TEXTURE_RECTANGLE, 42);
    assert_eq!(fb.d_units(), 3);

    // Units >= 192 are ignored without touching unit 0.
    fb.on_active_texture(GL_TEXTURE0 + 200);
    fb.on_bind_texture(GL_TEXTURE_2D, 42);
    assert_eq!(fb.d_units(), 3);

    // Replacing and unbinding decrement d_units accurately.
    fb.on_active_texture(GL_TEXTURE0 + 1);
    fb.on_bind_texture(GL_TEXTURE_RECTANGLE, 99);
    assert_eq!(fb.d_units(), 2);
    fb.on_active_texture(GL_TEXTURE0);
    fb.on_bind_texture(GL_TEXTURE_2D, 0);
    assert_eq!(fb.d_units(), 1);

    // Bind D on unit 0 again (now units 0 and 1 hold D), delete unrelated texture, then D.
    fb.on_bind_texture(GL_TEXTURE_2D, 42);
    assert_eq!(fb.d_units(), 2);
    fb.on_delete_textures(&[99]);
    assert_eq!(fb.d_units(), 2);
    assert!(fb.depth_dirty());

    fb.on_delete_textures(&[42]);
    assert_eq!(fb.d_units(), 0);
    assert!(fb.depth_dirty());

    // Changing D recounts across all bound slots.
    fb.on_active_texture(GL_TEXTURE0);
    fb.on_bind_texture(GL_TEXTURE_2D, 55);
    fb.on_active_texture(GL_TEXTURE0 + 3);
    fb.on_bind_texture(GL_TEXTURE_2D, 55);
    fb.set_depth_tex(77);
    assert_eq!(fb.d_units(), 0);
    fb.set_depth_tex(55);
    assert_eq!(fb.d_units(), 2);
}

#[test]
fn bind_slot_keeps_first_target_and_returns_different_unwrapped() {
    let slot = AtomicPtr::new(std::ptr::null_mut());
    let wrapper = 0x1000usize as *mut c_void;
    let first = 0x2000usize as *mut c_void;
    let second = 0x3000usize as *mut c_void;

    assert!(bind_slot(&slot, wrapper, std::ptr::null_mut()).is_null());
    assert_eq!(bind_slot(&slot, wrapper, first), wrapper);
    assert_eq!(bind_slot(&slot, wrapper, first), wrapper);
    assert_eq!(bind_slot(&slot, wrapper, second), second);
    assert_eq!(slot.load(Ordering::Acquire), first);
}

// ---- 2. Live GL tests (MODE_CORE and MODE_COMPAT) ----

struct GlFns {
    active_texture: extern "C" fn(GLenum),
    bind_texture: extern "C" fn(GLenum, GLuint),
    delete_textures: extern "C" fn(GLsizei, *const GLuint),
    gen_textures: extern "C" fn(GLsizei, *mut GLuint),
    tex_image_2d:
        extern "C" fn(GLenum, GLint, GLint, GLsizei, GLsizei, GLint, GLenum, GLenum, *const c_void),
    tex_parameteri: extern "C" fn(GLenum, GLenum, GLint),
    gen_framebuffers: extern "C" fn(GLsizei, *mut GLuint),
    bind_framebuffer: extern "C" fn(GLenum, GLuint),
    delete_framebuffers: extern "C" fn(GLsizei, *const GLuint),
    framebuffer_texture_2d: extern "C" fn(GLenum, GLenum, GLenum, GLuint, GLint),
    framebuffer_renderbuffer: extern "C" fn(GLenum, GLenum, GLenum, GLuint),
    check_framebuffer_status: extern "C" fn(GLenum) -> GLenum,
    gen_renderbuffers: extern "C" fn(GLsizei, *mut GLuint),
    bind_renderbuffer: extern "C" fn(GLenum, GLuint),
    renderbuffer_storage: extern "C" fn(GLenum, GLenum, GLsizei, GLsizei),
    delete_renderbuffers: extern "C" fn(GLsizei, *const GLuint),
    gen_vertex_arrays: extern "C" fn(GLsizei, *mut GLuint),
    bind_vertex_array: extern "C" fn(GLuint),
    create_shader: extern "C" fn(GLenum) -> GLuint,
    shader_source: extern "C" fn(GLuint, GLsizei, *const *const u8, *const GLint),
    compile_shader: extern "C" fn(GLuint),
    get_shaderiv: extern "C" fn(GLuint, GLenum, *mut GLint),
    get_shader_info_log: extern "C" fn(GLuint, GLsizei, *mut GLsizei, *mut u8),
    create_program: extern "C" fn() -> GLuint,
    attach_shader: extern "C" fn(GLuint, GLuint),
    link_program: extern "C" fn(GLuint),
    get_programiv: extern "C" fn(GLuint, GLenum, *mut GLint),
    get_program_info_log: extern "C" fn(GLuint, GLsizei, *mut GLsizei, *mut u8),
    use_program: extern "C" fn(GLuint),
    delete_program: extern "C" fn(GLuint),
    get_uniform_location: extern "C" fn(GLuint, *const u8) -> GLint,
    uniform1i: extern "C" fn(GLint, GLint),
    uniform1f: extern "C" fn(GLint, f32),
    viewport: extern "C" fn(GLint, GLint, GLsizei, GLsizei),
    clear_color: extern "C" fn(f32, f32, f32, f32),
    clear: extern "C" fn(GLbitfield),
    clear_bufferfv: extern "C" fn(GLenum, GLint, *const f32),
    clear_bufferfi: extern "C" fn(GLenum, GLint, f32, GLint),
    draw_buffers: extern "C" fn(GLsizei, *const GLenum),
    enable: extern "C" fn(GLenum),
    disable: extern "C" fn(GLenum),
    depth_mask: extern "C" fn(GLboolean),
    depth_func: extern "C" fn(GLenum),
    blend_func: extern "C" fn(GLenum, GLenum),
    draw_arrays: extern "C" fn(GLenum, GLint, GLsizei),
    draw_arrays_instanced: extern "C" fn(GLenum, GLint, GLsizei, GLsizei),
    read_pixels: extern "C" fn(GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, *mut c_void),
    flush: extern "C" fn(),
    get_error: extern "C" fn() -> GLenum,
}

impl GlFns {
    fn resolve() -> Self {
        Self {
            active_texture: gl("glActiveTexture"),
            bind_texture: gl("glBindTexture"),
            delete_textures: gl("glDeleteTextures"),
            gen_textures: gl("glGenTextures"),
            tex_image_2d: gl("glTexImage2D"),
            tex_parameteri: gl("glTexParameteri"),
            gen_framebuffers: gl("glGenFramebuffers"),
            bind_framebuffer: gl("glBindFramebuffer"),
            delete_framebuffers: gl("glDeleteFramebuffers"),
            framebuffer_texture_2d: gl("glFramebufferTexture2D"),
            framebuffer_renderbuffer: gl("glFramebufferRenderbuffer"),
            check_framebuffer_status: gl("glCheckFramebufferStatus"),
            gen_renderbuffers: gl("glGenRenderbuffers"),
            bind_renderbuffer: gl("glBindRenderbuffer"),
            renderbuffer_storage: gl("glRenderbufferStorage"),
            delete_renderbuffers: gl("glDeleteRenderbuffers"),
            gen_vertex_arrays: gl("glGenVertexArrays"),
            bind_vertex_array: gl("glBindVertexArray"),
            create_shader: gl("glCreateShader"),
            shader_source: gl("glShaderSource"),
            compile_shader: gl("glCompileShader"),
            get_shaderiv: gl("glGetShaderiv"),
            get_shader_info_log: gl("glGetShaderInfoLog"),
            create_program: gl("glCreateProgram"),
            attach_shader: gl("glAttachShader"),
            link_program: gl("glLinkProgram"),
            get_programiv: gl("glGetProgramiv"),
            get_program_info_log: gl("glGetProgramInfoLog"),
            use_program: gl("glUseProgram"),
            delete_program: gl("glDeleteProgram"),
            get_uniform_location: gl("glGetUniformLocation"),
            uniform1i: gl("glUniform1i"),
            uniform1f: gl("glUniform1f"),
            viewport: gl("glViewport"),
            clear_color: gl("glClearColor"),
            clear: gl("glClear"),
            clear_bufferfv: gl("glClearBufferfv"),
            clear_bufferfi: gl("glClearBufferfi"),
            draw_buffers: gl("glDrawBuffers"),
            enable: gl("glEnable"),
            disable: gl("glDisable"),
            depth_mask: gl("glDepthMask"),
            depth_func: gl("glDepthFunc"),
            blend_func: gl("glBlendFunc"),
            draw_arrays: gl("glDrawArrays"),
            draw_arrays_instanced: gl("glDrawArraysInstanced"),
            read_pixels: gl("glReadPixels"),
            flush: gl("glFlush"),
            get_error: gl("glGetError"),
        }
    }

    fn compile_program(&self, vs_body: &str, fs_body: &str) -> GLuint {
        let p = (self.create_program)();
        for (stage, body) in [(0x8B31u32, vs_body), (0x8B30u32, fs_body)] {
            let s = (self.create_shader)(stage);
            let full = format!("#version 410 core\n{body}\0");
            let ptr = full.as_ptr();
            (self.shader_source)(s, 1, &ptr, std::ptr::null());
            (self.compile_shader)(s);
            let mut ok = 0;
            (self.get_shaderiv)(s, 0x8B81, &mut ok);
            if ok != 1 {
                let mut log = vec![0u8; 4096];
                let mut n = 0;
                (self.get_shader_info_log)(s, 4096, &mut n, log.as_mut_ptr());
                panic!(
                    "shader compile failed: {}",
                    String::from_utf8_lossy(&log[..n.max(0) as usize])
                );
            }
            (self.attach_shader)(p, s);
        }
        (self.link_program)(p);
        let mut ok = 0;
        (self.get_programiv)(p, 0x8B82, &mut ok);
        if ok != 1 {
            let mut log = vec![0u8; 4096];
            let mut n = 0;
            (self.get_program_info_log)(p, 4096, &mut n, log.as_mut_ptr());
            panic!(
                "program link failed: {}",
                String::from_utf8_lossy(&log[..n.max(0) as usize])
            );
        }
        p
    }

    fn make_tex(
        &self,
        internal: GLenum,
        w: GLsizei,
        h: GLsizei,
        fmt: GLenum,
        ty: GLenum,
        data: *const c_void,
    ) -> GLuint {
        let mut t = 0;
        (self.gen_textures)(1, &mut t);
        (self.bind_texture)(GL_TEXTURE_2D, t);
        (self.tex_image_2d)(GL_TEXTURE_2D, 0, internal as GLint, w, h, 0, fmt, ty, data);
        (self.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
        (self.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
        t
    }

    fn uniform_loc(&self, prog: GLuint, name: &std::ffi::CStr) -> GLint {
        (self.get_uniform_location)(prog, name.as_ptr().cast())
    }
}

fn new_context(mode: i32) -> (*mut c_void, GlFns) {
    // SAFETY: fresh CGL context owned by this test thread.
    let ctx = unsafe {
        let ctx = vmm_gl_context_create(mode, std::ptr::null_mut());
        assert!(!ctx.is_null(), "no accelerated CGL context");
        assert_eq!(vmm_gl_make_current(ctx), 1);
        ctx
    };
    let g = GlFns::resolve();
    let mut vao = 0;
    (g.gen_vertex_arrays)(1, &mut vao);
    (g.bind_vertex_array)(vao);
    (ctx, g)
}

fn run_small_fbo_test(mode: i32) {
    const S: GLsizei = 64;
    let (ctx, g) = new_context(mode);

    let fs_vs = "void main(){ vec2 uv = vec2(gl_VertexID & 1, gl_VertexID >> 1) * 2.0; \
                 gl_Position = vec4(uv * 2.0 - 1.0, 0.0, 1.0); }";
    let depth_vs = "uniform float z_ndc; \
                    void main(){ vec2 uv = vec2(gl_VertexID & 1, gl_VertexID >> 1) * 2.0; \
                    gl_Position = vec4(uv * 2.0 - 1.0, z_ndc, 1.0); }";
    let sample_fs = "uniform sampler2D depth_tex; out vec4 o; \
                     void main(){ float d = texture(depth_tex, gl_FragCoord.xy / vec2(64.0)).x; \
                     o = vec4(d, 0.0, 1.0 - d, 1.0); }";
    let solid_fs = "out vec4 o; void main(){ o = vec4(0.0, 1.0, 0.0, 1.0); }";

    let prog_sample = g.compile_program(fs_vs, sample_fs);
    let prog_write = g.compile_program(depth_vs, solid_fs);
    let loc_depth = g.uniform_loc(prog_sample, c"depth_tex");
    let loc_z = g.uniform_loc(prog_write, c"z_ndc");

    let color_tex = g.make_tex(GL_RGBA8, S, S, GL_RGBA, GL_UNSIGNED_BYTE, std::ptr::null());
    let depth_tex = g.make_tex(
        GL_DEPTH24_STENCIL8,
        S,
        S,
        GL_DEPTH_STENCIL,
        GL_UNSIGNED_INT_24_8,
        std::ptr::null(),
    );
    let dummy_px: [u8; 4] = [128, 0, 128, 255];
    let dummy_tex = g.make_tex(
        GL_RGBA8,
        1,
        1,
        GL_RGBA,
        GL_UNSIGNED_BYTE,
        dummy_px.as_ptr().cast(),
    );

    let mut fbos = [0u32; 3];
    (g.gen_framebuffers)(3, fbos.as_mut_ptr());

    // FBO 0: colour + depth texture (sampled on unit 0).
    (g.bind_framebuffer)(GL_FRAMEBUFFER, fbos[0]);
    (g.framebuffer_texture_2d)(
        GL_FRAMEBUFFER,
        GL_COLOR_ATTACHMENT0,
        GL_TEXTURE_2D,
        color_tex,
        0,
    );
    (g.framebuffer_texture_2d)(
        GL_FRAMEBUFFER,
        GL_DEPTH_STENCIL_ATTACHMENT,
        GL_TEXTURE_2D,
        depth_tex,
        0,
    );
    assert_eq!(
        (g.check_framebuffer_status)(GL_FRAMEBUFFER),
        GL_FRAMEBUFFER_COMPLETE
    );

    // FBO 1: same textures, used to test D bound on an unsampled unit in a fresh pass.
    (g.bind_framebuffer)(GL_FRAMEBUFFER, fbos[1]);
    (g.framebuffer_texture_2d)(
        GL_FRAMEBUFFER,
        GL_COLOR_ATTACHMENT0,
        GL_TEXTURE_2D,
        color_tex,
        0,
    );
    (g.framebuffer_texture_2d)(
        GL_FRAMEBUFFER,
        GL_DEPTH_STENCIL_ATTACHMENT,
        GL_TEXTURE_2D,
        depth_tex,
        0,
    );
    assert_eq!(
        (g.check_framebuffer_status)(GL_FRAMEBUFFER),
        GL_FRAMEBUFFER_COMPLETE
    );

    // FBO 2: colour texture + renderbuffer depth (D == 0).
    let mut depth_rb = 0;
    (g.gen_renderbuffers)(1, &mut depth_rb);
    (g.bind_renderbuffer)(GL_RENDERBUFFER, depth_rb);
    (g.renderbuffer_storage)(GL_RENDERBUFFER, GL_DEPTH24_STENCIL8, S, S);
    (g.bind_framebuffer)(GL_FRAMEBUFFER, fbos[2]);
    (g.framebuffer_texture_2d)(
        GL_FRAMEBUFFER,
        GL_COLOR_ATTACHMENT0,
        GL_TEXTURE_2D,
        color_tex,
        0,
    );
    (g.framebuffer_renderbuffer)(
        GL_FRAMEBUFFER,
        GL_DEPTH_STENCIL_ATTACHMENT,
        GL_RENDERBUFFER,
        depth_rb,
    );
    assert_eq!(
        (g.check_framebuffer_status)(GL_FRAMEBUFFER),
        GL_FRAMEBUFFER_COMPLETE
    );

    (g.viewport)(0, 0, S, S);
    let mut px = vec![0u8; (S * S * 4) as usize];

    // (1) Sampling draw -> depth-writing draw -> sampling draw on depth-texture FBO: 2 barriers.
    (g.bind_framebuffer)(GL_FRAMEBUFFER, fbos[0]);
    (g.clear_color)(0.0, 0.0, 0.0, 1.0);
    (g.depth_mask)(1);
    (g.clear)(GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT);
    (g.active_texture)(GL_TEXTURE0);
    (g.bind_texture)(GL_TEXTURE_2D, depth_tex);

    let b0 = barriers_now();
    (g.disable)(GL_DEPTH_TEST);
    (g.depth_mask)(0);
    (g.use_program)(prog_sample);
    (g.uniform1i)(loc_depth, 0);
    (g.draw_arrays)(GL_TRIANGLES, 0, 3);

    (g.enable)(GL_DEPTH_TEST);
    (g.depth_func)(GL_ALWAYS);
    (g.depth_mask)(1);
    (g.use_program)(prog_write);
    (g.uniform1f)(loc_z, -0.5); // NDC -0.5 -> depth 0.25
    (g.draw_arrays)(GL_TRIANGLES, 0, 3);

    (g.disable)(GL_DEPTH_TEST);
    (g.depth_mask)(0);
    (g.use_program)(prog_sample);
    (g.uniform1i)(loc_depth, 0);
    (g.draw_arrays)(GL_TRIANGLES, 0, 3);

    assert_eq!(barriers_now() - b0, 2, "read->write->read needs 2 barriers");
    (g.read_pixels)(
        0,
        0,
        S,
        S,
        GL_RGBA,
        GL_UNSIGNED_BYTE,
        px.as_mut_ptr().cast(),
    );
    for chunk in px.as_chunks::<4>().0 {
        assert!(
            (62..=66).contains(&chunk[0])
                && chunk[1] == 0
                && (189..=193).contains(&chunk[2])
                && chunk[3] == 255,
            "unexpected pixel after depth write+sample: {chunk:?}"
        );
    }
    assert_eq!((g.get_error)(), 0);

    // (2) D bound only to unit 1 while program samples unit 0 (dummy_tex): 0 barriers.
    (g.bind_framebuffer)(GL_FRAMEBUFFER, fbos[1]);
    (g.active_texture)(GL_TEXTURE0 + 1);
    (g.bind_texture)(GL_TEXTURE_2D, depth_tex);
    (g.active_texture)(GL_TEXTURE0);
    (g.bind_texture)(GL_TEXTURE_2D, dummy_tex);

    let b1 = barriers_now();
    (g.disable)(GL_DEPTH_TEST);
    (g.depth_mask)(0);
    (g.use_program)(prog_sample);
    (g.uniform1i)(loc_depth, 0);
    (g.draw_arrays)(GL_TRIANGLES, 0, 3);

    (g.enable)(GL_DEPTH_TEST);
    (g.depth_func)(GL_ALWAYS);
    (g.depth_mask)(1);
    (g.use_program)(prog_write);
    (g.uniform1f)(loc_z, 0.0);
    (g.draw_arrays)(GL_TRIANGLES, 0, 3);

    (g.disable)(GL_DEPTH_TEST);
    (g.depth_mask)(0);
    (g.use_program)(prog_sample);
    (g.uniform1i)(loc_depth, 0);
    (g.draw_arrays)(GL_TRIANGLES, 0, 3);

    assert_eq!(
        barriers_now() - b1,
        0,
        "D on an unsampled unit needs 0 barriers"
    );
    (g.read_pixels)(
        0,
        0,
        S,
        S,
        GL_RGBA,
        GL_UNSIGNED_BYTE,
        px.as_mut_ptr().cast(),
    );
    for chunk in px.as_chunks::<4>().0 {
        assert!(
            (126..=130).contains(&chunk[0])
                && chunk[1] == 0
                && (125..=129).contains(&chunk[2])
                && chunk[3] == 255,
            "unexpected pixel from dummy_tex: {chunk:?}"
        );
    }
    assert_eq!((g.get_error)(), 0);

    // (3) Renderbuffer depth attachment: 0 barriers even with depth_tex bound on unit 0.
    (g.bind_framebuffer)(GL_FRAMEBUFFER, fbos[2]);
    (g.active_texture)(GL_TEXTURE0 + 1);
    (g.bind_texture)(GL_TEXTURE_2D, 0);
    (g.active_texture)(GL_TEXTURE0);
    (g.bind_texture)(GL_TEXTURE_2D, depth_tex);

    let b2 = barriers_now();
    (g.disable)(GL_DEPTH_TEST);
    (g.depth_mask)(0);
    (g.use_program)(prog_sample);
    (g.uniform1i)(loc_depth, 0);
    (g.draw_arrays)(GL_TRIANGLES, 0, 3);

    (g.enable)(GL_DEPTH_TEST);
    (g.depth_func)(GL_ALWAYS);
    (g.depth_mask)(1);
    (g.use_program)(prog_write);
    (g.uniform1f)(loc_z, 0.5);
    (g.draw_arrays)(GL_TRIANGLES, 0, 3);

    (g.disable)(GL_DEPTH_TEST);
    (g.depth_mask)(0);
    (g.use_program)(prog_sample);
    (g.uniform1i)(loc_depth, 0);
    (g.draw_arrays)(GL_TRIANGLES, 0, 3);

    assert_eq!(
        barriers_now() - b2,
        0,
        "renderbuffer depth needs 0 barriers"
    );
    // depth_tex was written with NDC 0.0 (depth 0.5) in step (2).
    (g.read_pixels)(
        0,
        0,
        S,
        S,
        GL_RGBA,
        GL_UNSIGNED_BYTE,
        px.as_mut_ptr().cast(),
    );
    for chunk in px.as_chunks::<4>().0 {
        assert!(
            (126..=130).contains(&chunk[0])
                && chunk[1] == 0
                && (125..=129).contains(&chunk[2])
                && chunk[3] == 255,
            "unexpected pixel on renderbuffer FBO: {chunk:?}"
        );
    }

    // (4) A failed relink keeps the old executable running: a barrier before the
    // draw that also writes depth, and no GL error the unhooked draw does not raise.
    (g.bind_framebuffer)(GL_FRAMEBUFFER, fbos[0]);
    (g.use_program)(prog_sample);
    let bad = (g.create_shader)(0x8B30);
    let src = c"#version 410 core\nvoid main(){ broken";
    let ptr: *const u8 = src.as_ptr().cast();
    (g.shader_source)(bad, 1, &ptr, std::ptr::null());
    (g.compile_shader)(bad);
    (g.attach_shader)(prog_sample, bad);
    (g.link_program)(prog_sample);
    let mut linked = 1;
    (g.get_programiv)(prog_sample, 0x8B82, &mut linked);
    assert_eq!(linked, 0);
    while (g.get_error)() != 0 {}
    // Apple's driver may refuse this draw by itself; the hook must not change the outcome.
    let next = super::feedback::next_of(b"glDrawArrays").expect("wrapped");
    // SAFETY: the slot holds glDrawArrays' next entry point, which has this signature.
    let unhooked: extern "C" fn(GLenum, GLint, GLsizei) = unsafe { std::mem::transmute(next) };
    unhooked(GL_TRIANGLES, 0, 3);
    let expected = (g.get_error)();
    while (g.get_error)() != 0 {}
    let b3 = barriers_now();
    (g.disable)(GL_DEPTH_TEST);
    (g.draw_arrays)(GL_TRIANGLES, 0, 3);
    (g.enable)(GL_DEPTH_TEST);
    (g.depth_mask)(1);
    (g.draw_arrays)(GL_TRIANGLES, 0, 3);
    assert_eq!(
        (g.get_error)(),
        expected,
        "the hook changed the GL error after a failed relink"
    );
    assert_eq!((g.get_error)(), 0);
    assert_eq!(barriers_now() - b3, 1, "failed relink counts as sampling");

    (g.delete_framebuffers)(3, fbos.as_ptr());
    (g.delete_renderbuffers)(1, &depth_rb);
    let texs = [color_tex, depth_tex, dummy_tex];
    (g.delete_textures)(3, texs.as_ptr());
    (g.delete_program)(prog_sample);
    (g.delete_program)(prog_write);
    teardown(ctx);
}

#[test]
fn small_fbo_depth_feedback_core() {
    vmmate_gpulock::gpu_test_guard!();
    run_small_fbo_test(MODE_CORE);
}

#[test]
fn small_fbo_depth_feedback_compat() {
    vmmate_gpulock::gpu_test_guard!();
    run_small_fbo_test(MODE_COMPAT);
}

/// Port of the native CGL repro (`r4.c`): 1920x1080, 48 frames, 24 frames in flight.
/// FBO A writes depth `ds` and `gl_FragCoord.z` into `alb.a` (RGBA32F); FBO B (RGBA16F + `ds`)
/// samples `ds` to verify depth matches `alb.a` (error colour on mismatch), draws 40 instanced
/// quads with depth writes and `discard` outside a ring, then draws 40 soft particles that
/// sample `ds` again.
fn run_deferred_scene_test(mode: i32) {
    const W: GLsizei = 1920;
    const H: GLsizei = 1080;
    const FRAMES: usize = 48;
    const RING: usize = 24;
    const SOLID_INSTANCES: GLsizei = 300;
    const PARTICLE_INSTANCES: GLsizei = 40;

    let (ctx, g) = new_context(mode);

    let ds = g.make_tex(
        GL_DEPTH24_STENCIL8,
        W,
        H,
        GL_DEPTH_STENCIL,
        GL_UNSIGNED_INT_24_8,
        std::ptr::null(),
    );
    let alb = g.make_tex(GL_RGBA32F, W, H, GL_RGBA, GL_FLOAT, std::ptr::null());
    let col = g.make_tex(GL_RGBA16F, W, H, GL_RGBA, GL_FLOAT, std::ptr::null());
    let lit = g.make_tex(GL_R11F_G11F_B10F, W, H, GL_RGB, GL_FLOAT, std::ptr::null());
    let spc = g.make_tex(GL_R11F_G11F_B10F, W, H, GL_RGB, GL_FLOAT, std::ptr::null());

    let mut f = [0u32; 3]; // 0: FBO A, 1: FBO B, 2: light FBO
    (g.gen_framebuffers)(3, f.as_mut_ptr());

    (g.bind_framebuffer)(GL_FRAMEBUFFER, f[0]);
    (g.framebuffer_texture_2d)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, alb, 0);
    (g.framebuffer_texture_2d)(
        GL_FRAMEBUFFER,
        GL_DEPTH_STENCIL_ATTACHMENT,
        GL_TEXTURE_2D,
        ds,
        0,
    );
    assert_eq!(
        (g.check_framebuffer_status)(GL_FRAMEBUFFER),
        GL_FRAMEBUFFER_COMPLETE
    );

    (g.bind_framebuffer)(GL_FRAMEBUFFER, f[1]);
    (g.framebuffer_texture_2d)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, col, 0);
    (g.framebuffer_texture_2d)(
        GL_FRAMEBUFFER,
        GL_DEPTH_STENCIL_ATTACHMENT,
        GL_TEXTURE_2D,
        ds,
        0,
    );
    assert_eq!(
        (g.check_framebuffer_status)(GL_FRAMEBUFFER),
        GL_FRAMEBUFFER_COMPLETE
    );

    (g.bind_framebuffer)(GL_FRAMEBUFFER, f[2]);
    (g.framebuffer_texture_2d)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, lit, 0);
    (g.framebuffer_texture_2d)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT1, GL_TEXTURE_2D, spc, 0);
    (g.framebuffer_texture_2d)(
        GL_FRAMEBUFFER,
        GL_DEPTH_STENCIL_ATTACHMENT,
        GL_TEXTURE_2D,
        ds,
        0,
    );
    assert_eq!(
        (g.check_framebuffer_status)(GL_FRAMEBUFFER),
        GL_FRAMEBUFFER_COMPLETE
    );

    let mut ring_tex = [0u32; RING];
    let mut ring_fbo = [0u32; RING];
    (g.gen_framebuffers)(RING as GLsizei, ring_fbo.as_mut_ptr());
    for i in 0..RING {
        ring_tex[i] = g.make_tex(GL_RGBA8, W, H, GL_RGBA, GL_UNSIGNED_BYTE, std::ptr::null());
        (g.bind_framebuffer)(GL_FRAMEBUFFER, ring_fbo[i]);
        (g.framebuffer_texture_2d)(
            GL_FRAMEBUFFER,
            GL_COLOR_ATTACHMENT0,
            GL_TEXTURE_2D,
            ring_tex[i],
            0,
        );
        assert_eq!(
            (g.check_framebuffer_status)(GL_FRAMEBUFFER),
            GL_FRAMEBUFFER_COMPLETE
        );
    }

    let fs_vs = "out vec2 uv; \
                 void main(){ uv = vec2(gl_VertexID & 1, gl_VertexID >> 1) * 2.0; \
                 gl_Position = vec4(uv * 2.0 - 1.0, 0.0, 1.0); }";
    let solid_vs = "float h(float n){ return fract(sin(n) * 43758.5453); } \
                    uniform float t; \
                    out vec3 c; \
                    void main(){ \
                        float i = float(gl_InstanceID); \
                        vec2 q = vec2(gl_VertexID & 1, gl_VertexID >> 1); \
                        vec2 p = vec2(h(i + t), h(i * 1.7 + t)) * 2.2 - 1.1 \
                            + (q - 0.5) * (gl_InstanceID == 0 ? 6.0 : 0.5) \
                            * mat2(cos(i), sin(i), -sin(i), cos(i)); \
                        c = vec3(0.3 + 0.7 * h(i * 3.0), 0.5, 0.4); \
                        gl_Position = vec4(p, gl_InstanceID == 0 ? 0.99 : 0.2 + 0.7 * h(i * 5.0) + 0.05 * q.x, 1.0); \
                    }";
    let solid_fs = "in vec3 c; out vec4 o; void main(){ o = vec4(c, gl_FragCoord.z); }";
    let light_fs = "uniform sampler2D d, al, pv; \
                    layout(location = 0) out vec4 o; \
                    layout(location = 1) out vec4 s; \
                    void main(){ \
                        vec2 u = gl_FragCoord.xy / vec2(1920.0, 1080.0); \
                        float z = texture(d, u).x; \
                        vec4 p = texture(pv, u); \
                        o = vec4(vec3(0.8), 1.0); \
                        s = vec4(p.rgb * 0.05 * z, 1.0); \
                    }";
    let comb_fs = "uniform sampler2D d, al; \
                   in vec2 uv; out vec4 o; \
                   void main(){ \
                       vec2 u = gl_FragCoord.xy / vec2(1920.0, 1080.0); \
                       float z = texture(d, u).x; \
                       vec4 a = texture(al, u); \
                       o = vec4(a.rgb, 1.0); \
                       float e = a.a == 0.0 ? 1.0 : a.a; \
                       if (!(abs(z - e) <= 1e-5)) o = vec4(0.0, 0.0, 0.0, z); \
                   }";
    let quad_vs = "float h(float n){ return fract(sin(n) * 43758.5453); } \
                   uniform float t; \
                   out vec2 uv; \
                   void main(){ \
                       float i = float(gl_InstanceID) + 0.5; \
                       uv = vec2(gl_VertexID & 1, gl_VertexID >> 1); \
                       vec2 p = vec2(h(i + t), h(i * 1.3 + t)) * 2.0 - 1.0 \
                           + (uv - 0.5) * vec2(0.12, 0.2); \
                       gl_Position = vec4(p, 0.1 + 0.6 * h(i * 7.0), 1.0); \
                   }";
    let part_fs = "in vec2 uv; out vec4 o; \
                   void main(){ \
                       float r = length(uv - 0.5); \
                       if (r > 0.5 || r < 0.42) discard; \
                       o = vec4(1.0, 0.8, 0.1, 1.0); \
                   }";
    let soft_fs = "uniform sampler2D d; \
                   in vec2 uv; out vec4 o; \
                   void main(){ \
                       float z = texture(d, gl_FragCoord.xy / vec2(1920.0, 1080.0)).x; \
                       if (!(z >= 0.0 && z <= 1.0)) { o = vec4(-1000.0, -1000.0, -1000.0, 1.0); return; } \
                       float a = clamp((z - gl_FragCoord.z) * 3.0, 0.0, 1.0) * 0.3; \
                       o = vec4(vec3(0.5) * a, a); \
                   }";
    let fin_fs = "uniform sampler2D d; out vec4 o; \
                  void main(){ \
                      vec4 c = texture(d, gl_FragCoord.xy / vec2(1920.0, 1080.0)); \
                      o = vec4(clamp(c.rgb, 0.1, 1.0), 1.0); \
                      if (isnan(c.x) || isinf(c.x) || isnan(c.y) || isnan(c.z)) o = vec4(1.0, 0.0, 0.0, 1.0); \
                      else if (c.rgb == vec3(0.0) || c.g < -1.0) o = vec4(0.0, 0.0, 0.0, 1.0); \
                  }";

    let prog_solid = g.compile_program(solid_vs, solid_fs);
    let prog_light = g.compile_program(fs_vs, light_fs);
    let prog_comb = g.compile_program(fs_vs, comb_fs);
    let prog_part = g.compile_program(quad_vs, part_fs);
    let prog_soft = g.compile_program(quad_vs, soft_fs);
    let prog_fin = g.compile_program(fs_vs, fin_fs);

    let loc_solid_t = g.uniform_loc(prog_solid, c"t");
    let loc_light_al = g.uniform_loc(prog_light, c"al");
    let loc_light_pv = g.uniform_loc(prog_light, c"pv");
    let loc_comb_al = g.uniform_loc(prog_comb, c"al");
    let loc_part_t = g.uniform_loc(prog_part, c"t");
    let loc_soft_t = g.uniform_loc(prog_soft, c"t");

    let mut px = vec![0u8; (W * H * 4) as usize];
    let z4 = [0.0f32; 4];
    let db = [GL_COLOR_ATTACHMENT0, GL_COLOR_ATTACHMENT1];
    let b0 = barriers_now();

    for k in 0..FRAMES {
        (g.viewport)(0, 0, W, H);
        (g.active_texture)(GL_TEXTURE0);

        // FBO A: solid geometry writing depth `ds` and gl_FragCoord.z into alb.a.
        (g.bind_framebuffer)(GL_FRAMEBUFFER, f[0]);
        (g.depth_mask)(1);
        (g.depth_func)(GL_LEQUAL);
        (g.enable)(GL_DEPTH_TEST);
        (g.disable)(GL_BLEND);
        (g.clear_bufferfv)(GL_COLOR, 0, z4.as_ptr());
        (g.clear_bufferfi)(GL_DEPTH_STENCIL, 0, 1.0, 0);
        (g.use_program)(prog_solid);
        (g.uniform1f)(loc_solid_t, k as f32 * 0.01);
        (g.draw_arrays_instanced)(GL_TRIANGLE_STRIP, 0, 4, SOLID_INSTANCES);

        // Light pass sampling ds, alb, and previous frame's col.
        (g.bind_framebuffer)(GL_FRAMEBUFFER, f[2]);
        (g.draw_buffers)(2, db.as_ptr());
        (g.clear_color)(0.0, 0.0, 0.0, 0.0);
        (g.clear)(GL_COLOR_BUFFER_BIT);
        (g.disable)(GL_DEPTH_TEST);
        (g.depth_mask)(0);
        (g.enable)(GL_BLEND);
        (g.blend_func)(GL_ONE, GL_ONE);
        (g.use_program)(prog_light);
        (g.uniform1i)(loc_light_al, 1);
        (g.uniform1i)(loc_light_pv, 2);
        (g.active_texture)(GL_TEXTURE0 + 2);
        (g.bind_texture)(GL_TEXTURE_2D, col);
        (g.active_texture)(GL_TEXTURE0 + 1);
        (g.bind_texture)(GL_TEXTURE_2D, alb);
        (g.active_texture)(GL_TEXTURE0);
        (g.bind_texture)(GL_TEXTURE_2D, ds);
        (g.draw_arrays)(GL_TRIANGLES, 0, 3);
        (g.disable)(GL_BLEND);
        (g.active_texture)(GL_TEXTURE0 + 2);
        (g.bind_texture)(GL_TEXTURE_2D, 0);
        (g.active_texture)(GL_TEXTURE0);

        // FBO B: sample ds (comb) -> write ds with discard (part) -> sample ds (soft).
        (g.bind_framebuffer)(GL_FRAMEBUFFER, f[1]);
        (g.clear_color)(0.0, 0.0, 0.0, 0.0);
        (g.clear)(GL_COLOR_BUFFER_BIT | GL_STENCIL_BUFFER_BIT);
        (g.disable)(GL_DEPTH_TEST);
        (g.depth_mask)(0);
        (g.use_program)(prog_comb);
        (g.uniform1i)(loc_comb_al, 1);
        (g.active_texture)(GL_TEXTURE0 + 1);
        (g.bind_texture)(GL_TEXTURE_2D, alb);
        (g.active_texture)(GL_TEXTURE0);
        (g.bind_texture)(GL_TEXTURE_2D, ds);
        (g.draw_arrays)(GL_TRIANGLES, 0, 3);

        (g.enable)(GL_DEPTH_TEST);
        (g.depth_mask)(1);
        (g.use_program)(prog_part);
        (g.uniform1f)(loc_part_t, k as f32 * 0.02);
        (g.draw_arrays_instanced)(GL_TRIANGLE_STRIP, 0, 4, PARTICLE_INSTANCES);

        (g.depth_mask)(0);
        (g.enable)(GL_BLEND);
        (g.blend_func)(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
        (g.use_program)(prog_soft);
        (g.uniform1f)(loc_soft_t, k as f32 * 0.03);
        (g.draw_arrays_instanced)(GL_TRIANGLE_STRIP, 0, 4, PARTICLE_INSTANCES);
        (g.disable)(GL_BLEND);
        (g.disable)(GL_DEPTH_TEST);

        // Resolve into the ring RGBA8 FBO and kick the frame.
        (g.bind_framebuffer)(GL_FRAMEBUFFER, ring_fbo[k % RING]);
        (g.use_program)(prog_fin);
        (g.bind_texture)(GL_TEXTURE_2D, col);
        (g.draw_arrays)(GL_TRIANGLES, 0, 3);
        (g.flush)();

        if k % RING != RING - 1 {
            continue;
        }
        for (j, &rf) in ring_fbo.iter().enumerate() {
            (g.bind_framebuffer)(GL_FRAMEBUFFER, rf);
            (g.read_pixels)(
                0,
                0,
                W,
                H,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                px.as_mut_ptr().cast(),
            );
            let bad = px.as_chunks::<4>().0.iter().filter(|c| c[1] < 8).count();
            assert_eq!(
                bad,
                0,
                "mode {mode} frame {}: {bad} corrupt pixels (depth feedback hazard)",
                k + 1 - RING + j
            );
        }
    }

    assert_eq!(
        barriers_now() - b0,
        (FRAMES * 2) as u64,
        "2 barriers per frame (comb->part and part->soft)"
    );

    (g.delete_framebuffers)(3, f.as_ptr());
    (g.delete_framebuffers)(RING as GLsizei, ring_fbo.as_ptr());
    let texs = [ds, alb, col, lit, spc];
    (g.delete_textures)(texs.len() as GLsizei, texs.as_ptr());
    (g.delete_textures)(RING as GLsizei, ring_tex.as_ptr());
    for p in [
        prog_solid, prog_light, prog_comb, prog_part, prog_soft, prog_fin,
    ] {
        (g.delete_program)(p);
    }
    teardown(ctx);
}

#[test]
fn deferred_1080p_scene_no_depth_feedback_corruption_core() {
    vmmate_gpulock::gpu_test_guard!();
    run_deferred_scene_test(MODE_CORE);
}

#[test]
fn deferred_1080p_scene_no_depth_feedback_corruption_compat() {
    vmmate_gpulock::gpu_test_guard!();
    run_deferred_scene_test(MODE_COMPAT);
}
