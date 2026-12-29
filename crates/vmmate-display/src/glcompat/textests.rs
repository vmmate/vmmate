//! Legacy texture formats (tex.rs) through the fixed-function texture environment: pixel
//! tests on a real CGL 4.1 core context behind the compatibility layer.

use super::fftests::{Ff, ff_setup};
use super::tests::{CLEAR, GREEN, RED, assert_halves, gl, teardown};
use super::*;

const TEXTURE_2D: GLenum = 0x0DE1;
const MODELVIEW: GLenum = 0x1700;
const TEXTURE: GLenum = 0x1702;

type TexImage2D =
    extern "C" fn(GLenum, GLint, GLint, GLsizei, GLsizei, GLint, GLenum, GLenum, *const c_void);
type TexParami = extern "C" fn(GLenum, GLenum, GLint);

/// A w x h texture of `internal` from `data` in `format`, NEAREST, through the layer.
fn texture(internal: GLint, format: GLenum, w: GLsizei, h: GLsizei, data: &[u8]) -> GLuint {
    unsafe extern "C" {
        fn glGenTextures(n: GLsizei, ids: *mut GLuint);
        fn glPixelStorei(pname: GLenum, v: GLint);
    }
    let (bind, image, param): (extern "C" fn(GLenum, GLuint), TexImage2D, TexParami) = (
        gl("glBindTexture"),
        gl("glTexImage2D"),
        gl("glTexParameteri"),
    );
    let mut t = 0;
    // SAFETY: a context is current; data holds the texels (unpack alignment 1).
    unsafe {
        glGenTextures(1, &mut t);
        glPixelStorei(0x0CF5, 1);
    }
    bind(TEXTURE_2D, t);
    param(TEXTURE_2D, 0x2801, 0x2600);
    param(TEXTURE_2D, 0x2800, 0x2600);
    image(
        TEXTURE_2D,
        0,
        internal,
        w,
        h,
        0,
        format,
        GL_UNSIGNED_BYTE,
        data.as_ptr().cast(),
    );
    t
}

/// Texture environment mode for unit 0.
fn env(mode: GLint) {
    let f: TexParami = gl("glTexEnvi");
    f(0x2300, 0x2200, mode);
}

/// Left quad samples s = 0.25, right quad s = 0.75 (texture matrix shifts it).
fn two_quads(f: &Ff) {
    f.quad(0.0, 0.0, 4.0, 8.0);
    (f.matrix_mode)(TEXTURE);
    (f.translatef)(0.5, 0.0, 0.0);
    (f.matrix_mode)(MODELVIEW);
    f.quad(4.0, 0.0, 8.0, 8.0);
    (f.matrix_mode)(TEXTURE);
    (f.load_identity)();
    (f.matrix_mode)(MODELVIEW);
}

fn no_error() {
    // SAFETY: a context is current.
    assert_eq!(unsafe { glGetError() }, 0);
}

#[test]
fn luminance_reads_as_grey_with_the_fragment_alpha() {
    vmmate_gpulock::gpu_test_guard!();
    let (ctx, f) = ff_setup();
    texture(0x1909, 0x1909, 2, 1, &[255, 0]); // GL_LUMINANCE
    no_error();
    (f.enable)(TEXTURE_2D);
    env(0x1E01); // REPLACE: colour from the texture, alpha from the fragment
    (f.color4f)(1.0, 0.0, 0.0, 0.5);
    two_quads(&f);
    assert_halves([255, 255, 255, 128], [0, 0, 0, 128]);
    teardown(ctx);
}

#[test]
fn alpha_textures_keep_the_fragment_colour_and_alpha_test_them() {
    vmmate_gpulock::gpu_test_guard!();
    let (ctx, f) = ff_setup();
    texture(0x1906, 0x1906, 2, 1, &[255, 64]); // GL_ALPHA
    no_error();
    (f.enable)(TEXTURE_2D);
    // MODULATE (default) on an ALPHA texture: colour unchanged, alpha multiplied.
    (f.color3f)(1.0, 0.0, 0.0);
    let alpha: extern "C" fn(GLenum, f32) = gl("glAlphaFunc");
    alpha(0x0204, 0.5); // GREATER
    (f.enable)(0x0BC0);
    two_quads(&f); // texel 1 (alpha 64) is discarded
    assert_halves(RED, CLEAR);
    teardown(ctx);
}

#[test]
fn luminance_alpha_and_intensity() {
    vmmate_gpulock::gpu_test_guard!();
    let (ctx, f) = ff_setup();
    // LUMINANCE_ALPHA texels (L 0, A 255) and (L 255, A 0); MODULATE with white.
    texture(0x190A, 0x190A, 2, 1, &[0, 255, 255, 0]);
    no_error();
    (f.enable)(TEXTURE_2D);
    (f.color3f)(1.0, 1.0, 1.0);
    two_quads(&f);
    assert_halves([0, 0, 0, 255], [255, 255, 255, 0]);
    // INTENSITY (internal) from LUMINANCE data: I = 255 everywhere: (1, 1, 1, 1) x green.
    texture(0x8049, 0x1909, 2, 1, &[255, 255]);
    no_error();
    (f.color4f)(0.0, 1.0, 0.0, 1.0);
    two_quads(&f);
    assert_halves(GREEN, GREEN);
    teardown(ctx);
}

#[test]
fn numeric_formats_clamp_and_automatic_mipmaps() {
    vmmate_gpulock::gpu_test_guard!();
    unsafe extern "C" {
        fn glGetTexParameteriv(target: GLenum, pname: GLenum, out: *mut GLint);
    }
    let (ctx, f) = ff_setup();
    // Internal format 3 (RGB): REPLACE keeps the fragment alpha.
    texture(3, 0x1907, 2, 1, &[0, 255, 0, 255, 0, 0]);
    no_error();
    (f.enable)(TEXTURE_2D);
    env(0x1E01);
    (f.color4f)(1.0, 1.0, 1.0, 0.5);
    two_quads(&f);
    assert_halves([0, 255, 0, 128], [255, 0, 0, 128]);
    // GL_CLAMP becomes CLAMP_TO_EDGE: s = 1.25 samples the last texel.
    let param: TexParami = gl("glTexParameteri");
    param(TEXTURE_2D, 0x2802, 0x2900);
    no_error();
    let mut wrap = 0;
    // SAFETY: a context is current.
    unsafe { glGetTexParameteriv(TEXTURE_2D, 0x2802, &mut wrap) };
    assert_eq!(wrap, 0x812F);
    (f.matrix_mode)(TEXTURE);
    (f.translatef)(1.0, 0.0, 0.0);
    (f.matrix_mode)(MODELVIEW);
    f.quad(0.0, 0.0, 4.0, 8.0);
    assert_halves([255, 0, 0, 128], [255, 0, 0, 128]);
    (f.matrix_mode)(TEXTURE);
    (f.load_identity)();
    (f.matrix_mode)(MODELVIEW);
    // GL_GENERATE_MIPMAP: a mipmapped filter on a texture with only level 0 uploaded is
    // complete (green); without it, sampling would give black.
    let t = texture(4, 0x1908, 2, 2, &[[0u8, 255, 0, 255]; 4].concat());
    let bind: extern "C" fn(GLenum, GLuint) = gl("glBindTexture");
    param(TEXTURE_2D, 0x2801, 0x2700); // NEAREST_MIPMAP_NEAREST
    param(TEXTURE_2D, 0x8191, 1); // GENERATE_MIPMAP
    no_error();
    let image: TexImage2D = gl("glTexImage2D");
    let green = [[0u8, 255, 0, 255]; 4].concat();
    image(
        TEXTURE_2D,
        0,
        0x8058,
        2,
        2,
        0,
        0x1908,
        GL_UNSIGNED_BYTE,
        green.as_ptr().cast(),
    );
    bind(TEXTURE_2D, t);
    (f.color4f)(1.0, 1.0, 1.0, 1.0);
    f.quad(0.0, 0.0, 8.0, 8.0);
    assert_halves(GREEN, GREEN);
    teardown(ctx);
}
