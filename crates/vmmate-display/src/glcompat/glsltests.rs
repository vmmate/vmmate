//! Legacy GLSL built-ins (glsl.rs) driven by the fixed-function state: pixel tests on a
//! real CGL 4.1 core context behind the compatibility layer.

use super::fftests::{ff_setup, texture};
use super::tests::{BLUE, CLEAR, GREEN, RED, assert_halves, gl, program, teardown};
use super::*;

const QUADS: GLenum = 7;
const MODELVIEW: GLenum = 0x1700;
const TEXTURE: GLenum = 0x1702;
const VERTEX_ARRAY: GLenum = 0x8074;
const FLOAT: GLenum = 0x1406;
const YELLOW: [u8; 4] = [255, 255, 0, 255];

#[test]
fn ftransform_colour_and_texcoord_builtins() {
    vmmate_gpulock::gpu_test_guard!();
    let (ctx, f) = ff_setup();
    // GLSL 1.10 the classic way: ftransform, gl_Color -> gl_FrontColor -> gl_Color,
    // gl_MultiTexCoord0 through gl_TextureMatrix into gl_TexCoord[0].
    let vs = "void main() {\n  gl_FrontColor = gl_Color;\n\
              gl_TexCoord[0] = gl_TextureMatrix[0] * gl_MultiTexCoord0;\n\
              gl_Position = ftransform();\n}\n";
    let fs = "uniform sampler2D tex;\n\
              void main() { gl_FragColor = gl_Color * texture2D(tex, gl_TexCoord[0].st); }\n";
    program(vs, fs).unwrap();
    texture(&[YELLOW, BLUE]);
    // Yellow texel x cyan = green on the left.
    (f.color3f)(0.0, 1.0, 1.0);
    f.quad(0.0, 0.0, 4.0, 8.0);
    // Matrices changed between draws are uploaded again: the texture matrix picks the
    // blue texel, the modelview moves the quad right.
    (f.matrix_mode)(TEXTURE);
    (f.translatef)(0.5, 0.0, 0.0);
    (f.matrix_mode)(MODELVIEW);
    (f.translatef)(4.0, 0.0, 0.0);
    (f.color3f)(1.0, 1.0, 1.0);
    f.quad(0.0, 0.0, 4.0, 8.0);
    assert_halves(GREEN, BLUE);
    teardown(ctx);
}

#[test]
fn mvp_matrix_vertex_arrays_and_fog_uniforms() {
    vmmate_gpulock::gpu_test_guard!();
    unsafe extern "C" {
        fn glGetUniformLocation(p: GLuint, name: *const u8) -> GLint;
        fn glUniform1f(loc: GLint, v: f32);
    }
    let (ctx, f) = ff_setup();
    // gl_ModelViewProjectionMatrix * gl_Vertex from client arrays; the colour comes from
    // gl_Fog.color (the fog state) scaled by an app uniform of its own.
    let vs =
        "#version 120\nvoid main() { gl_Position = gl_ModelViewProjectionMatrix * gl_Vertex; }\n";
    let fs = "#version 120\nuniform float k;\n\
              void main() { gl_FragColor = vec4(gl_Fog.color.rgb * k, 1.0); }\n";
    let p = program(vs, fs).unwrap();
    // SAFETY: the program is current.
    unsafe { glUniform1f(glGetUniformLocation(p, c"k".as_ptr().cast()), 1.0) };
    let fogfv: extern "C" fn(GLenum, *const f32) = gl("glFogfv");
    fogfv(0x0B66, [1.0f32, 0.0, 0.0, 1.0].as_ptr());
    let pos: [[f32; 2]; 4] = [[4.0, 0.0], [8.0, 0.0], [8.0, 8.0], [4.0, 8.0]];
    (f.vertex_pointer)(2, FLOAT, 0, pos.as_ptr().cast());
    (f.enable_client)(VERTEX_ARRAY);
    let draw: extern "C" fn(GLenum, GLint, GLsizei) = gl("glDrawArrays");
    draw(QUADS, 0, 4);
    assert_halves(CLEAR, RED);
    // A state change between draws reaches the program (fog colour now green).
    fogfv(0x0B66, [0.0f32, 1.0, 0.0, 1.0].as_ptr());
    (f.translatef)(-4.0, 0.0, 0.0);
    draw(QUADS, 0, 4);
    assert_halves(GREEN, RED);
    teardown(ctx);
}

#[test]
fn lighting_builtins() {
    vmmate_gpulock::gpu_test_guard!();
    let (ctx, f) = ff_setup();
    let vs = "varying vec3 n;\nvoid main() { n = gl_NormalMatrix * gl_Normal; gl_Position = ftransform(); }\n";
    let fs = "varying vec3 n;\nvoid main() {\n\
              float d = max(dot(normalize(n), normalize(gl_LightSource[0].position.xyz)), 0.0);\n\
              gl_FragColor = vec4(d * gl_LightSource[0].diffuse.rgb * gl_FrontMaterial.diffuse.rgb, 1.0);\n}\n";
    program(vs, fs).unwrap();
    let material: extern "C" fn(GLenum, GLenum, *const f32) = gl("glMaterialfv");
    material(0x0408, 0x1201, [0.0f32, 0.0, 1.0, 1.0].as_ptr());
    (f.normal3f)(0.0, 0.0, 1.0);
    f.quad(0.0, 0.0, 4.0, 8.0);
    assert_halves(BLUE, CLEAR);
    teardown(ctx);
}
