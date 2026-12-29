//! Legacy context requests on 4.1 core (docs/designs/gl-compat.md, step 1): the mode
//! switch, the extensions legacy apps look for, their ARB/EXT entry points, and a legacy
//! app's typical frame through them.

use super::fftests::ff_setup;
use super::tests::{BLUE, GREEN, assert_halves, gl, teardown};
use super::*;

/// The entry point Wine would get for `name` (layer first, then the framework).
fn proc(name: &str) -> *mut c_void {
    let mut n = name.as_bytes().to_vec();
    n.push(0);
    // SAFETY: NUL-terminated.
    let p = unsafe { vmm_gl_get_proc_address(n.as_ptr()) };
    if p.is_null() {
        // SAFETY: as above.
        unsafe { libc::dlsym(libc::RTLD_DEFAULT, n.as_ptr().cast()) }
    } else {
        p
    }
}

/// OBS1's stats wrappers sit under an ARB/EXT spelling exactly when the layer resolves it to
/// its core function (glLinkProgramARB, glUseProgramObjectARB), so an app that uses that
/// spelling is counted like one that uses the core name; glCompileShaderARB is not aliased and
/// stays the framework's.
#[test]
fn arb_spellings_resolve_to_the_core_names_stats_wrappers() {
    // gpu-test-guard: cpu-only: resolves names, makes no GL call
    assert_eq!(proc("glLinkProgramARB"), proc("glLinkProgram"));
    assert_eq!(proc("glUseProgramObjectARB"), proc("glUseProgram"));
    if crate::statline::enabled() {
        assert_eq!(
            feedback::next_of(b"glLinkProgram").unwrap_or_else(|| proc("glLinkProgram")),
            w_link_program as *mut c_void
        );
        assert_eq!(proc("glUseProgram"), w_use_program as *mut c_void);
    }
    // SAFETY: NUL-terminated.
    assert!(unsafe { vmm_gl_get_proc_address(c"glCompileShaderARB".as_ptr().cast()) }.is_null());
    assert_ne!(proc("glCreateShaderObjectARB"), proc("glCreateShader"));
}

#[test]
fn legacy_requests_default_to_core_with_the_layer() {
    // VMMATE_GL_LEGACY is not set for tests: legacy requests get the layer.
    assert_eq!(crate::gl::vmm_gl_legacy_mode(), crate::gl::MODE_COMPAT);
}

#[test]
fn legacy_extensions_are_listed_and_their_entry_points_resolve() {
    vmmate_gpulock::gpu_test_guard!();
    let (ctx, _f) = ff_setup();
    let get: extern "C" fn(GLenum, *mut GLint) = gl("glGetIntegerv");
    let stri: extern "C" fn(GLenum, GLuint) -> *const u8 = gl("glGetStringi");
    let mut n = 0;
    get(GL_NUM_EXTENSIONS, &mut n);
    let names: Vec<String> = (0..n as GLuint)
        // SAFETY: GL returns NUL-terminated strings for valid indices.
        .map(|i| unsafe { std::ffi::CStr::from_ptr(stri(GL_EXTENSIONS, i).cast()) })
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    for e in [
        "GL_ARB_multitexture",
        "GL_ARB_vertex_buffer_object",
        "GL_EXT_framebuffer_object",
        "GL_ARB_texture_non_power_of_two",
        "GL_SGIS_generate_mipmap",
        "GL_ARB_compatibility",
    ] {
        assert!(names.iter().any(|x| x == e), "{e} missing from {names:?}");
    }
    // No duplicates of what the framework lists itself.
    let mut sorted = names.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), names.len());
    let gets: extern "C" fn(GLenum) -> *const u8 = gl("glGetString");
    // SAFETY: as above.
    let all = unsafe { std::ffi::CStr::from_ptr(gets(GL_EXTENSIONS).cast()) };
    assert_eq!(all.to_str().unwrap().split(' ').count(), names.len());
    // ARB/EXT spellings: the layer's wrappers or the core functions.
    assert_eq!(proc("glActiveTextureARB"), proc("glActiveTexture"));
    assert_eq!(proc("glBindBufferARB"), proc("glBindBuffer"));
    assert_eq!(proc("glMultiTexCoord2fARB"), proc("glMultiTexCoord2f"));
    assert_eq!(proc("glUseProgramObjectARB"), proc("glUseProgram"));
    assert_eq!(proc("glGenFramebuffersEXT"), proc("glGenFramebuffers"));
    assert_eq!(proc("glGenBuffersARB"), proc("glGenBuffers"));
    // Not aliased: different semantics (shader objects take handles, not names).
    assert_ne!(proc("glCreateShaderObjectARB"), proc("glCreateShader"));
    teardown(ctx);
}

#[test]
fn a_legacy_frame_through_arb_entry_points() {
    vmmate_gpulock::gpu_test_guard!();
    let (ctx, f) = ff_setup();
    // A VBO through the ARB names, multitexture through glActiveTextureARB, then
    // glDrawArrays(GL_QUADS) with glVertexPointer into the buffer.
    // SAFETY: each pointer is the GL function of that name with this signature.
    unsafe {
        let gen_buffers: extern "C" fn(GLsizei, *mut GLuint) =
            std::mem::transmute(proc("glGenBuffersARB"));
        let bind: extern "C" fn(GLenum, GLuint) = std::mem::transmute(proc("glBindBufferARB"));
        let data: extern "C" fn(GLenum, GLsizeiptr, *const c_void, GLenum) =
            std::mem::transmute(proc("glBufferDataARB"));
        let active: extern "C" fn(GLenum) = std::mem::transmute(proc("glActiveTextureARB"));
        let mut vbo = 0;
        gen_buffers(1, &mut vbo);
        bind(GL_ARRAY_BUFFER, vbo);
        let pos: [[f32; 2]; 8] = [
            [0.0, 0.0],
            [4.0, 0.0],
            [4.0, 8.0],
            [0.0, 8.0],
            [4.0, 0.0],
            [8.0, 0.0],
            [8.0, 8.0],
            [4.0, 8.0],
        ];
        data(GL_ARRAY_BUFFER, 64, pos.as_ptr().cast(), 0x88E4);
        (f.vertex_pointer)(2, 0x1406, 0, std::ptr::null());
        bind(GL_ARRAY_BUFFER, 0);
        (f.enable_client)(0x8074);
        active(0x84C1);
        active(0x84C0);
        let draw: extern "C" fn(GLenum, GLint, GLsizei) = gl("glDrawArrays");
        (f.color3f)(0.0, 1.0, 0.0);
        draw(7, 0, 4);
        (f.color3f)(0.0, 0.0, 1.0);
        draw(7, 4, 4);
    }
    assert_halves(GREEN, BLUE);
    teardown(ctx);
}
