//! Fixed-function pipeline pixel tests: each runs natively against a real CGL 4.1 core
//! context behind the compatibility layer, calling GL the way Wine does (entry points
//! resolved by name), on an 8x8 framebuffer with exact colour checks.

use super::tests::{BLUE, CLEAR, GREEN, H, RED, W, assert_halves, gl, pixel, setup, teardown};
use super::*;
use crate::gl::{MODE_COMPAT, MODE_LEGACY};

type F0 = extern "C" fn();
type F1u = extern "C" fn(GLenum);
type F2u = extern "C" fn(GLenum, GLenum);
type F2f = extern "C" fn(f32, f32);
type F3f = extern "C" fn(f32, f32, f32);
type F4f = extern "C" fn(f32, f32, f32, f32);
type Ortho = extern "C" fn(f64, f64, f64, f64, f64, f64);
type Pointer = extern "C" fn(GLint, GLenum, GLsizei, *const c_void);
type GetFv = extern "C" fn(GLenum, *mut f32);
type ParamFv = extern "C" fn(GLenum, GLenum, *const f32);

const QUADS: GLenum = 7;
const MODELVIEW: GLenum = 0x1700;
const PROJECTION: GLenum = 0x1701;
const TEXTURE: GLenum = 0x1702;
const VERTEX_ARRAY: GLenum = 0x8074;
const COLOR_ARRAY: GLenum = 0x8076;
const TEXCOORD_ARRAY: GLenum = 0x8078;
const TEXTURE_2D: GLenum = 0x0DE1;
const FLOAT: GLenum = 0x1406;
const YELLOW: [u8; 4] = [255, 255, 0, 255];

/// The fixed-function entry points the tests use.
pub(super) struct Ff {
    pub(super) begin: F1u,
    pub(super) end: F0,
    pub(super) vertex2f: F2f,
    pub(super) color3f: F3f,
    pub(super) color4f: F4f,
    pub(super) normal3f: F3f,
    pub(super) texcoord2f: F2f,
    pub(super) matrix_mode: F1u,
    pub(super) load_identity: F0,
    pub(super) ortho: Ortho,
    pub(super) push: F0,
    pub(super) pop: F0,
    pub(super) translatef: F3f,
    pub(super) rectf: F4f,
    pub(super) enable: F1u,
    pub(super) disable: F1u,
    pub(super) enable_client: F1u,
    pub(super) shade_model: F1u,
    pub(super) vertex_pointer: Pointer,
    pub(super) color_pointer: Pointer,
    pub(super) texcoord_pointer: Pointer,
    pub(super) get_floatv: GetFv,
    pub(super) use_program: F1u,
}

impl Ff {
    fn load() -> Self {
        Self {
            begin: gl("glBegin"),
            end: gl("glEnd"),
            vertex2f: gl("glVertex2f"),
            color3f: gl("glColor3f"),
            color4f: gl("glColor4f"),
            normal3f: gl("glNormal3f"),
            texcoord2f: gl("glTexCoord2f"),
            matrix_mode: gl("glMatrixMode"),
            load_identity: gl("glLoadIdentity"),
            ortho: gl("glOrtho"),
            push: gl("glPushMatrix"),
            pop: gl("glPopMatrix"),
            translatef: gl("glTranslatef"),
            rectf: gl("glRectf"),
            enable: gl("glEnable"),
            disable: gl("glDisable"),
            enable_client: gl("glEnableClientState"),
            shade_model: gl("glShadeModel"),
            vertex_pointer: gl("glVertexPointer"),
            color_pointer: gl("glColorPointer"),
            texcoord_pointer: gl("glTexCoordPointer"),
            get_floatv: gl("glGetFloatv"),
            use_program: gl("glUseProgram"),
        }
    }

    /// Pixel coordinates: glOrtho(0, 8, 0, 8) and an identity modelview.
    fn pixel_space(&self) {
        (self.matrix_mode)(PROJECTION);
        (self.load_identity)();
        (self.ortho)(0.0, W as f64, 0.0, H as f64, -2.0, 2.0);
        (self.matrix_mode)(MODELVIEW);
        (self.load_identity)();
    }

    /// A quad from (x0, y0) to (x1, y1) in immediate mode.
    pub(super) fn quad(&self, x0: f32, y0: f32, x1: f32, y1: f32) {
        (self.begin)(QUADS);
        (self.texcoord2f)(0.25, 0.5);
        (self.vertex2f)(x0, y0);
        (self.vertex2f)(x1, y0);
        (self.vertex2f)(x1, y1);
        (self.vertex2f)(x0, y1);
        (self.end)();
    }
}

/// A compatibility context with no program bound and pixel-space matrices.
pub(super) fn ff_setup() -> (*mut c_void, Ff) {
    let ctx = setup(MODE_COMPAT);
    let f = Ff::load();
    (f.use_program)(0);
    f.pixel_space();
    (ctx, f)
}

fn clear() {
    unsafe extern "C" {
        fn glClear(mask: GLbitfield);
    }
    // SAFETY: a context is current.
    unsafe { glClear(0x4000) };
}

fn column(x: i32) -> Vec<[u8; 4]> {
    (0..H).map(|y| pixel(x, y)).collect()
}

/// A texture of `texels` (RGBA, `w` x 1), NEAREST, bound to unit 0.
pub(super) fn texture(texels: &[[u8; 4]]) -> GLuint {
    unsafe extern "C" {
        fn glGenTextures(n: GLsizei, ids: *mut GLuint);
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
    let bind: F2u = gl("glBindTexture");
    let mut t = 0;
    // SAFETY: a context is current; texels hold w x 1 RGBA pixels.
    unsafe {
        glGenTextures(1, &mut t);
        bind(TEXTURE_2D, t);
        glTexParameteri(TEXTURE_2D, 0x2801, 0x2600); // MIN_FILTER NEAREST
        glTexParameteri(TEXTURE_2D, 0x2800, 0x2600); // MAG_FILTER NEAREST
        glTexImage2D(
            TEXTURE_2D,
            0,
            0x8058,
            texels.len() as GLsizei,
            1,
            0,
            0x1908,
            GL_UNSIGNED_BYTE,
            texels.as_ptr().cast(),
        );
    }
    t
}

#[test]
fn immediate_mode_quads_with_matrix_stack() {
    vmmate_gpulock::gpu_test_guard!();
    let (ctx, f) = ff_setup();
    (f.color3f)(1.0, 0.0, 0.0);
    f.quad(0.0, 0.0, 4.0, 8.0);
    // Push, move right, glRect in green, pop.
    (f.push)();
    (f.translatef)(4.0, 0.0, 0.0);
    (f.color3f)(0.0, 1.0, 0.0);
    (f.rectf)(0.0, 0.0, 4.0, 8.0);
    let mut depth = 0.0;
    (f.get_floatv)(0x0BA3, &mut depth);
    assert_eq!(depth, 2.0, "modelview stack depth after push");
    (f.pop)();
    assert_halves(RED, GREEN);
    let mut m = [0.0f32; 16];
    (f.get_floatv)(0x0BA6, m.as_mut_ptr());
    assert_eq!(m, ffmath::IDENTITY, "pop restored the modelview matrix");
    let mut p = [0.0f32; 16];
    (f.get_floatv)(0x0BA7, p.as_mut_ptr());
    assert_eq!(p[0], 0.25, "projection is glOrtho(0, 8, ...)");
    let mut col = [0.0f32; 4];
    (f.get_floatv)(0x0B00, col.as_mut_ptr());
    assert_eq!(col, [0.0, 1.0, 0.0, 1.0], "current colour");
    // The app still sees no program bound.
    let get: extern "C" fn(GLenum, *mut GLint) = gl("glGetIntegerv");
    let mut prog = -1;
    get(0x8B8D, &mut prog);
    assert_eq!(prog, 0);
    teardown(ctx);
}

#[test]
fn quad_strip_and_polygon_keep_the_provoking_vertex_in_flat_shading() {
    vmmate_gpulock::gpu_test_guard!();
    let (ctx, f) = ff_setup();
    (f.shade_model)(0x1D00); // FLAT
    // Quad strip: the quad's colour is its last vertex (2i + 3), red.
    (f.begin)(8);
    for (x, y, c) in [
        (0.0, 0.0, BLUE),
        (4.0, 0.0, BLUE),
        (0.0, 8.0, BLUE),
        (4.0, 8.0, RED),
    ] {
        (f.color3f)(
            c[0] as f32 / 255.0,
            c[1] as f32 / 255.0,
            c[2] as f32 / 255.0,
        );
        (f.vertex2f)(x, y);
    }
    (f.end)();
    // Polygon: its first vertex, green.
    (f.begin)(9);
    for (x, y, c) in [
        (4.0, 0.0, GREEN),
        (8.0, 0.0, BLUE),
        (8.0, 8.0, BLUE),
        (4.0, 8.0, BLUE),
    ] {
        (f.color3f)(
            c[0] as f32 / 255.0,
            c[1] as f32 / 255.0,
            c[2] as f32 / 255.0,
        );
        (f.vertex2f)(x, y);
    }
    (f.end)();
    assert_halves(RED, GREEN);
    teardown(ctx);
}

#[test]
fn client_arrays_draw_quads_through_arrays_and_elements() {
    vmmate_gpulock::gpu_test_guard!();
    let (ctx, f) = ff_setup();
    // Junk quad first (blue, everywhere), then the left quad in red.
    let pos: [[f32; 2]; 8] = [
        [0.0, 0.0],
        [8.0, 0.0],
        [8.0, 8.0],
        [0.0, 8.0],
        [0.0, 0.0],
        [4.0, 0.0],
        [4.0, 8.0],
        [0.0, 8.0],
    ];
    let mut col = [BLUE; 8];
    col[4..].fill(RED);
    (f.vertex_pointer)(2, FLOAT, 0, pos.as_ptr().cast());
    (f.color_pointer)(4, GL_UNSIGNED_BYTE, 0, col.as_ptr().cast());
    (f.enable_client)(VERTEX_ARRAY);
    (f.enable_client)(COLOR_ARRAY);
    let draw: extern "C" fn(GLenum, GLint, GLsizei) = gl("glDrawArrays");
    draw(QUADS, 4, 4);
    assert_halves(RED, CLEAR);
    // The same quad shifted right through glDrawElements(GL_QUADS) with u16 indices.
    clear();
    col[4..].fill(GREEN);
    (f.translatef)(4.0, 0.0, 0.0);
    let idx: [u16; 4] = [4, 5, 6, 7];
    let de: extern "C" fn(GLenum, GLsizei, GLenum, *const c_void) = gl("glDrawElements");
    de(QUADS, 4, GL_UNSIGNED_SHORT, idx.as_ptr().cast());
    assert_halves(CLEAR, GREEN);
    // Triangles from the same arrays still take the plain path (with the matrices).
    clear();
    (f.load_identity)();
    let tri: [u16; 6] = [4, 5, 6, 4, 6, 7];
    de(4, 6, GL_UNSIGNED_SHORT, tri.as_ptr().cast());
    assert_halves(GREEN, CLEAR);
    teardown(ctx);
}

#[test]
fn texture_env_modulate_and_replace_with_texture_matrix() {
    vmmate_gpulock::gpu_test_guard!();
    let (ctx, f) = ff_setup();
    // Texel 0 yellow, texel 1 blue; texcoord s = 0.25 picks texel 0.
    texture(&[YELLOW, BLUE]);
    (f.enable)(TEXTURE_2D);
    let env: extern "C" fn(GLenum, GLenum, GLint) = gl("glTexEnvi");
    // MODULATE (the default): yellow x cyan = green.
    (f.color3f)(0.0, 1.0, 1.0);
    f.quad(0.0, 0.0, 4.0, 8.0);
    // REPLACE: the texel, whatever the colour.
    env(0x2300, 0x2200, 0x1E01);
    f.quad(4.0, 0.0, 8.0, 8.0);
    assert_halves(GREEN, YELLOW);
    let is: extern "C" fn(GLenum) -> GLboolean = gl("glIsEnabled");
    assert_eq!(is(TEXTURE_2D), 1);
    // The texture matrix moves s by +0.5: texel 1.
    clear();
    (f.matrix_mode)(TEXTURE);
    (f.translatef)(0.5, 0.0, 0.0);
    (f.matrix_mode)(MODELVIEW);
    f.quad(0.0, 0.0, 4.0, 8.0);
    // Texturing off: the plain colour again.
    (f.disable)(TEXTURE_2D);
    f.quad(4.0, 0.0, 8.0, 8.0);
    assert_halves(BLUE, [0, 255, 255, 255]);
    // Texture coordinates from a client array (unit 0).
    clear();
    (f.enable)(TEXTURE_2D);
    (f.matrix_mode)(TEXTURE);
    (f.load_identity)();
    (f.matrix_mode)(MODELVIEW);
    let pos: [[f32; 2]; 4] = [[0.0, 0.0], [4.0, 0.0], [4.0, 8.0], [0.0, 8.0]];
    let uv = [[0.75f32, 0.5]; 4];
    (f.vertex_pointer)(2, FLOAT, 0, pos.as_ptr().cast());
    (f.texcoord_pointer)(2, FLOAT, 0, uv.as_ptr().cast());
    (f.enable_client)(VERTEX_ARRAY);
    (f.enable_client)(TEXCOORD_ARRAY);
    let draw: extern "C" fn(GLenum, GLint, GLsizei) = gl("glDrawArrays");
    draw(QUADS, 0, 4);
    assert_halves(BLUE, CLEAR);
    teardown(ctx);
}

#[test]
fn alpha_test_discards_and_keeps() {
    vmmate_gpulock::gpu_test_guard!();
    let (ctx, f) = ff_setup();
    let alpha: extern "C" fn(GLenum, f32) = gl("glAlphaFunc");
    alpha(0x0204, 0.5); // GREATER
    (f.enable)(0x0BC0);
    (f.color4f)(1.0, 0.0, 0.0, 0.75);
    f.quad(0.0, 0.0, 4.0, 8.0);
    (f.color4f)(0.0, 1.0, 0.0, 0.25);
    f.quad(4.0, 0.0, 8.0, 8.0);
    assert_halves([255, 0, 0, 191], CLEAR);
    // Disabled: everything draws.
    (f.disable)(0x0BC0);
    f.quad(4.0, 0.0, 8.0, 8.0);
    assert_halves([255, 0, 0, 191], [0, 255, 0, 64]);
    teardown(ctx);
}

#[test]
fn linear_and_exp_fog_by_eye_distance() {
    vmmate_gpulock::gpu_test_guard!();
    let (ctx, f) = ff_setup();
    let fogi: extern "C" fn(GLenum, GLint) = gl("glFogi");
    let fogf: extern "C" fn(GLenum, f32) = gl("glFogf");
    let fogfv: extern "C" fn(GLenum, *const f32) = gl("glFogfv");
    fogi(0x0B65, 0x2601); // LINEAR
    fogf(0x0B63, 0.0);
    fogf(0x0B64, 1.0);
    fogfv(0x0B66, [0.0f32, 0.0, 1.0, 1.0].as_ptr());
    (f.enable)(0x0B60);
    (f.color3f)(1.0, 0.0, 0.0);
    f.quad(0.0, 0.0, 4.0, 8.0); // eye distance 0: no fog
    (f.push)();
    (f.translatef)(0.0, 0.0, -1.0); // distance 1 = fog end: all fog
    f.quad(4.0, 0.0, 8.0, 8.0);
    (f.pop)();
    assert_halves(RED, BLUE);
    // EXP with a large density at distance 1: fog colour; at 0: the object.
    clear();
    fogi(0x0B65, 0x0800);
    fogf(0x0B62, 50.0);
    f.quad(0.0, 0.0, 4.0, 8.0);
    (f.translatef)(0.0, 0.0, -1.0);
    f.quad(4.0, 0.0, 8.0, 8.0);
    assert_halves(RED, BLUE);
    teardown(ctx);
}

#[test]
fn per_vertex_lighting_diffuse_and_emission() {
    vmmate_gpulock::gpu_test_guard!();
    let (ctx, f) = ff_setup();
    let material: ParamFv = gl("glMaterialfv");
    let light_model: extern "C" fn(GLenum, *const f32) = gl("glLightModelfv");
    let zero = [0.0f32, 0.0, 0.0, 1.0];
    light_model(0x0B53, zero.as_ptr());
    material(0x0408, 0x1200, zero.as_ptr()); // ambient
    material(0x0408, 0x1201, [1.0f32, 0.0, 0.0, 1.0].as_ptr()); // diffuse red
    (f.enable)(0x0B50); // LIGHTING
    (f.enable)(0x4000); // LIGHT0: white, directional along +z
    (f.normal3f)(0.0, 0.0, 1.0);
    f.quad(0.0, 0.0, 4.0, 8.0);
    // Facing away from the light, with a blue emission: only the emission.
    (f.normal3f)(0.0, 0.0, -1.0);
    material(0x0408, 0x1600, [0.0f32, 0.0, 1.0, 1.0].as_ptr());
    f.quad(4.0, 0.0, 8.0, 8.0);
    assert_halves(RED, BLUE);
    // Colour material: the vertex colour becomes ambient and diffuse.
    clear();
    material(0x0408, 0x1600, zero.as_ptr());
    (f.normal3f)(0.0, 0.0, 1.0);
    (f.enable)(0x0B57);
    (f.color3f)(0.0, 1.0, 0.0);
    f.quad(0.0, 0.0, 4.0, 8.0);
    assert_halves(GREEN, CLEAR);
    teardown(ctx);
}

#[test]
fn display_lists_record_and_replay() {
    vmmate_gpulock::gpu_test_guard!();
    let (ctx, f) = ff_setup();
    let gen_lists: extern "C" fn(GLsizei) -> GLuint = gl("glGenLists");
    let new: extern "C" fn(GLuint, GLenum) = gl("glNewList");
    let end: F0 = gl("glEndList");
    let call: extern "C" fn(GLuint) = gl("glCallList");
    let draw: extern "C" fn(GLenum, GLint, GLsizei) = gl("glDrawArrays");
    let l = gen_lists(2);
    assert_ne!(l, 0);
    // List l: green rectangle on the left (compiled only: nothing drawn yet).
    new(l, 0x1300);
    (f.color3f)(0.0, 1.0, 0.0);
    (f.rectf)(0.0, 0.0, 4.0, 8.0);
    end();
    assert_halves(CLEAR, CLEAR);
    // List l + 1: client arrays are read at compile time.
    let pos: [[f32; 2]; 4] = [[4.0, 0.0], [8.0, 0.0], [8.0, 8.0], [4.0, 8.0]];
    let mut col = [BLUE; 4];
    (f.vertex_pointer)(2, FLOAT, 0, pos.as_ptr().cast());
    (f.color_pointer)(4, GL_UNSIGNED_BYTE, 0, col.as_ptr().cast());
    (f.enable_client)(VERTEX_ARRAY);
    (f.enable_client)(COLOR_ARRAY);
    new(l + 1, 0x1300);
    draw(QUADS, 0, 4);
    end();
    col.fill(RED);
    assert_halves(CLEAR, CLEAR);
    (f.color3f)(1.0, 1.0, 1.0);
    call(l);
    call(l + 1);
    assert_halves(GREEN, BLUE);
    let is_list: extern "C" fn(GLuint) -> GLboolean = gl("glIsList");
    assert_eq!(is_list(l + 1), 1);
    teardown(ctx);
}

#[test]
fn wide_lines_become_quads() {
    vmmate_gpulock::gpu_test_guard!();
    let (ctx, f) = ff_setup();
    let width: extern "C" fn(f32) = gl("glLineWidth");
    width(4.0);
    // A horizontal line through y = 4: rows 2..=5 (4 pixels), all columns.
    (f.color3f)(1.0, 1.0, 0.0);
    (f.begin)(1); // LINES
    (f.vertex2f)(0.0, 4.0);
    (f.vertex2f)(8.0, 4.0);
    (f.end)();
    for x in [0, 3, 7] {
        let want: Vec<[u8; 4]> = (0..H)
            .map(|y| if (2..6).contains(&y) { YELLOW } else { CLEAR })
            .collect();
        assert_eq!(column(x), want, "column {x}");
    }
    let mut w = 0.0;
    (f.get_floatv)(0x0B21, &mut w);
    assert_eq!(w, 4.0, "the app's line width");
    // A vertical line strip from client arrays, 2 pixels wide around x = 6.
    clear();
    width(2.0);
    let pos: [[f32; 2]; 3] = [[6.0, 0.0], [6.0, 4.0], [6.0, 8.0]];
    (f.vertex_pointer)(2, FLOAT, 0, pos.as_ptr().cast());
    (f.enable_client)(VERTEX_ARRAY);
    let draw: extern "C" fn(GLenum, GLint, GLsizei) = gl("glDrawArrays");
    draw(3, 0, 3); // LINE_STRIP
    for y in 0..H {
        for x in 0..W {
            let want = if x == 5 || x == 6 { YELLOW } else { CLEAR };
            assert_eq!(pixel(x, y), want, "({x},{y})");
        }
    }
    teardown(ctx);
}

#[test]
fn app_programs_and_the_fixed_function_program_alternate() {
    vmmate_gpulock::gpu_test_guard!();
    let ctx = setup(MODE_COMPAT);
    let f = Ff::load();
    let mut prog = 0;
    let get: extern "C" fn(GLenum, *mut GLint) = gl("glGetIntegerv");
    get(0x8B8D, &mut prog);
    assert_ne!(prog, 0, "setup's GLSL ES program");
    // Fixed function with no program, then the app's program again (it draws its
    // attribute 1 colour from client memory), then fixed function.
    (f.use_program)(0);
    f.pixel_space();
    (f.color3f)(0.0, 0.0, 1.0);
    f.quad(0.0, 0.0, 4.0, 8.0);
    (f.use_program)(prog as GLuint);
    let pos: [[f32; 2]; 6] = [
        [0.0, -1.0],
        [1.0, -1.0],
        [1.0, 1.0],
        [0.0, -1.0],
        [1.0, 1.0],
        [0.0, 1.0],
    ];
    let col = [GREEN; 6];
    let ptr: extern "C" fn(GLuint, GLint, GLenum, GLboolean, GLsizei, *const c_void) =
        gl("glVertexAttribPointer");
    let en: extern "C" fn(GLuint) = gl("glEnableVertexAttribArray");
    ptr(0, 2, FLOAT, 0, 0, pos.as_ptr().cast());
    ptr(1, 4, GL_UNSIGNED_BYTE, 1, 0, col.as_ptr().cast());
    en(0);
    en(1);
    let draw: extern "C" fn(GLenum, GLint, GLsizei) = gl("glDrawArrays");
    draw(4, 0, 6);
    assert_halves(BLUE, GREEN);
    teardown(ctx);
}

#[test]
fn legacy_contexts_get_apples_own_fixed_function() {
    vmmate_gpulock::gpu_test_guard!();
    unsafe extern "C" {
        fn glClearColor(r: f32, g: f32, b: f32, a: f32);
        fn glViewport(x: GLint, y: GLint, w: GLsizei, h: GLsizei);
        fn glBindFramebuffer(target: GLenum, fb: GLuint);
    }
    // SAFETY: fresh context, current on this thread only.
    let ctx = unsafe {
        let ctx = crate::gl::vmm_gl_context_create(MODE_LEGACY, std::ptr::null_mut());
        assert!(!ctx.is_null());
        assert_eq!(crate::gl::vmm_gl_make_current(ctx), 1);
        let mut slot = std::ptr::null_mut();
        let fbo = crate::gl::vmm_gl_fb_ensure(&mut slot, W, H, ctx, 0);
        glBindFramebuffer(0x8D40, fbo);
        glViewport(0, 0, W, H);
        glClearColor(0.0, 0.0, 0.0, 1.0);
        clear();
        ctx
    };
    // The same entry points pass straight through to Apple's 2.1 implementation.
    let f = Ff::load();
    f.pixel_space();
    (f.color3f)(0.0, 1.0, 0.0);
    f.quad(4.0, 0.0, 8.0, 8.0);
    assert_halves(CLEAR, GREEN);
    teardown(ctx);
}

/// The light model's state answers queries (opengl32's wglCopyContext / wglShareLists
/// re-apply it and the app reads it back; Wine's opengl32 test_sharelists).
#[test]
fn light_model_state_is_queryable() {
    vmmate_gpulock::gpu_test_guard!();
    let (ctx, _f) = ff_setup();
    let light_modelfv: extern "C" fn(GLenum, *const f32) = gl("glLightModelfv");
    let light_modeli: extern "C" fn(GLenum, GLint) = gl("glLightModeli");
    let get_floatv: extern "C" fn(GLenum, *mut f32) = gl("glGetFloatv");
    let get_integerv: extern "C" fn(GLenum, *mut GLint) = gl("glGetIntegerv");
    let mut v = [9.0f32; 4];
    get_floatv(0x0B53, v.as_mut_ptr());
    assert_eq!(v, [0.2, 0.2, 0.2, 1.0], "the initial scene ambient");
    light_modelfv(0x0B53, [0.0f32, 1.0, 0.0, 1.0].as_ptr());
    light_modeli(0x0B52, 1); // TWO_SIDE
    get_floatv(0x0B53, v.as_mut_ptr());
    assert_eq!(v, [0.0, 1.0, 0.0, 1.0]);
    let mut i = [7];
    get_integerv(0x0B52, i.as_mut_ptr());
    assert_eq!(i[0], 1);
    get_integerv(0x0B51, i.as_mut_ptr()); // LOCAL_VIEWER: initial false
    assert_eq!(i[0], 0);
    teardown(ctx);
}

/// glDrawPixels (emulated over core) at the raster position: glRasterPos through the
/// matrices and viewport, glWindowPos directly, scaled by glPixelZoom; an invalid raster
/// position (outside the clip volume) draws nothing.
#[test]
fn draw_pixels_at_the_raster_position_with_zoom() {
    vmmate_gpulock::gpu_test_guard!();
    let (ctx, _f) = ff_setup();
    let raster2i: extern "C" fn(GLint, GLint) = gl("glRasterPos2i");
    let window2i: extern "C" fn(GLint, GLint) = gl("glWindowPos2i");
    let zoom: extern "C" fn(f32, f32) = gl("glPixelZoom");
    let draw: unsafe extern "C" fn(GLsizei, GLsizei, GLenum, GLenum, *const c_void) =
        gl("glDrawPixels");
    let get_floatv: extern "C" fn(GLenum, *mut f32) = gl("glGetFloatv");
    let get_integerv: extern "C" fn(GLenum, *mut GLint) = gl("glGetIntegerv");
    let (red, green, blue) = ([255u8, 0, 0, 255], [0u8, 255, 0, 255], [0u8, 0, 255, 255]);
    raster2i(2, 3); // pixel space: window (2, 3)
    let mut pos = [0.0f32; 4];
    get_floatv(0x0B07, pos.as_mut_ptr());
    assert_eq!(&pos[..2], &[2.0, 3.0]);
    // SAFETY: one RGBA pixel.
    unsafe { draw(1, 1, 0x1908, 0x1401, red.as_ptr().cast()) };
    assert_eq!(pixel(2, 3), RED);
    assert_eq!(pixel(1, 3), CLEAR);
    zoom(2.0, 2.0);
    window2i(4, 4);
    // SAFETY: as above.
    unsafe { draw(1, 1, 0x1908, 0x1401, green.as_ptr().cast()) };
    for (x, y) in [(4, 4), (5, 4), (4, 5), (5, 5)] {
        assert_eq!(pixel(x, y), GREEN, "zoomed pixel at ({x}, {y})");
    }
    assert_eq!(pixel(6, 6), CLEAR);
    zoom(1.0, 1.0);
    // a raster position a hair below a pixel boundary (float error through the matrices)
    // rounds to it, as Mesa does
    let raster2f: extern "C" fn(f32, f32) = gl("glRasterPos2f");
    raster2f(5.99999, 0.99999);
    // SAFETY: as above.
    unsafe { draw(1, 1, 0x1908, 0x1401, red.as_ptr().cast()) };
    assert_eq!(pixel(6, 1), RED, "rounded raster position");
    assert_eq!(pixel(5, 0), CLEAR);
    raster2i(100, 100); // outside the clip volume
    let mut valid = [7];
    get_integerv(0x0B08, valid.as_mut_ptr());
    assert_eq!(valid[0], 0);
    // SAFETY: as above.
    unsafe { draw(1, 1, 0x1908, 0x1401, blue.as_ptr().cast()) };
    assert_eq!(
        pixel(7, 7),
        CLEAR,
        "nothing drawn at an invalid raster position"
    );
    teardown(ctx);
}

/// glRasterPos, glWindowPos and glPixelZoom are display-list commands: compiled, not run, and
/// a list's glRasterPos uses the matrices and viewport current when the list runs.
/// GL_MESA_window_pos names resolve too (the 4-forms keep w).
#[test]
fn raster_position_in_display_lists_and_mesa_names() {
    vmmate_gpulock::gpu_test_guard!();
    let (ctx, _f) = ff_setup();
    let gen_lists: extern "C" fn(GLsizei) -> GLuint = gl("glGenLists");
    let new: extern "C" fn(GLuint, GLenum) = gl("glNewList");
    let end: F0 = gl("glEndList");
    let call: extern "C" fn(GLuint) = gl("glCallList");
    let raster2i: extern "C" fn(GLint, GLint) = gl("glRasterPos2i");
    let window2i: extern "C" fn(GLint, GLint) = gl("glWindowPos2i");
    let zoom: extern "C" fn(f32, f32) = gl("glPixelZoom");
    let translate: extern "C" fn(f32, f32, f32) = gl("glTranslatef");
    let get_floatv: extern "C" fn(GLenum, *mut f32) = gl("glGetFloatv");
    let pos = || {
        let mut p = [0.0f32; 4];
        get_floatv(0x0B07, p.as_mut_ptr());
        p
    };
    let zooms = || {
        let mut z = [0.0f32; 2];
        get_floatv(0x0D16, z.as_mut_ptr());
        get_floatv(0x0D17, z[1..].as_mut_ptr());
        z
    };
    window2i(1, 1);
    let l = gen_lists(2);
    new(l, 0x1300); // GL_COMPILE: recorded only
    raster2i(2, 3);
    zoom(2.0, 3.0);
    end();
    assert_eq!(&pos()[..2], &[1.0, 1.0], "compiled, not run");
    assert_eq!(zooms(), [1.0, 1.0]);
    translate(1.0, 1.0, 0.0); // the list's glRasterPos sees the matrix current when it runs
    call(l);
    assert_eq!(&pos()[..2], &[3.0, 4.0]);
    assert_eq!(zooms(), [2.0, 3.0]);
    new(l + 1, 0x1301); // GL_COMPILE_AND_EXECUTE
    window2i(5, 6);
    end();
    assert_eq!(&pos()[..2], &[5.0, 6.0]);
    window2i(0, 0);
    call(l + 1);
    assert_eq!(&pos()[..2], &[5.0, 6.0], "glWindowPos replayed");
    let mesa2i: extern "C" fn(GLint, GLint) = gl("glWindowPos2iMESA");
    let arb2i: extern "C" fn(GLint, GLint) = gl("glWindowPos2iARB");
    let mesa4f: extern "C" fn(f32, f32, f32, f32) = gl("glWindowPos4fMESA");
    mesa2i(7, 2);
    assert_eq!(&pos()[..2], &[7.0, 2.0]);
    arb2i(2, 7);
    assert_eq!(&pos()[..2], &[2.0, 7.0]);
    mesa4f(3.0, 5.0, 0.5, 2.0);
    assert_eq!(pos(), [3.0, 5.0, 0.5, 2.0]);
    teardown(ctx);
}

/// GL_COMBINE (ARB_texture_env_combine / _dot3): the functions, sources, operands and
/// scales a fixed-function app sets, against a yellow texel and a cyan primary colour.
/// Penny Arcade Adventures (Torque) refused to start without the extensions.
#[test]
fn texture_env_combine_functions_sources_and_scales() {
    vmmate_gpulock::gpu_test_guard!();
    let (ctx, f) = ff_setup();
    texture(&[YELLOW, YELLOW]);
    (f.enable)(TEXTURE_2D);
    let env: extern "C" fn(GLenum, GLenum, GLint) = gl("glTexEnvi");
    let envf: extern "C" fn(GLenum, GLenum, f32) = gl("glTexEnvf");
    let (te, mode, rgb) = (0x2300, 0x2200, 0x8571);
    env(te, mode, 0x8570); // GL_COMBINE
    (f.color3f)(0.0, 1.0, 1.0);
    // ADD(texture, previous): yellow + cyan saturates to white; SUBTRACT: yellow - cyan = red
    env(te, rgb, 0x0104);
    f.quad(0.0, 0.0, 4.0, 8.0);
    env(te, rgb, 0x84E7);
    f.quad(4.0, 0.0, 8.0, 8.0);
    assert_halves([255, 255, 255, 255], RED);
    // REPLACE(primary colour): cyan; DOT3_RGB(texture, texture): 4 * 0.75 saturates to white
    clear();
    env(te, rgb, 0x1E01);
    env(te, 0x8580, 0x8577); // SRC0_RGB = PRIMARY_COLOR
    f.quad(0.0, 0.0, 4.0, 8.0);
    env(te, 0x8580, 0x1702); // SRC0_RGB = TEXTURE
    env(te, 0x8581, 0x1702); // SRC1_RGB = TEXTURE
    env(te, rgb, 0x86AE);
    f.quad(4.0, 0.0, 8.0, 8.0);
    assert_halves([0, 255, 255, 255], [255, 255, 255, 255]);
    // MODULATE(texture, 1 - previous) = yellow * red = red; RGB_SCALE 2 on a half grey
    // primary: yellow * 0.5 * 2 = yellow
    clear();
    env(te, 0x8581, 0x8578); // SRC1_RGB = PREVIOUS
    env(te, rgb, 0x2100);
    env(te, 0x8591, 0x0301); // OPERAND1_RGB = ONE_MINUS_SRC_COLOR
    f.quad(0.0, 0.0, 4.0, 8.0);
    env(te, 0x8591, 0x0300);
    envf(te, 0x8573, 2.0);
    (f.color3f)(0.5, 0.5, 0.5);
    f.quad(4.0, 0.0, 8.0, 8.0);
    let (l, r) = (pixel(1, H / 2), pixel(W - 2, H / 2));
    assert_eq!(l, RED);
    assert!(r[0] >= 250 && r[1] >= 250 && r[2] <= 3, "{r:?}");
    teardown(ctx);
}

/// The combiner state packs into the program key's table losslessly, and invalid values
/// leave it unchanged (no GL needed).
#[test]
fn combine_state_packs_and_rejects_invalid_values() {
    use super::ff::Combine;
    let mut c = Combine::DEFAULT;
    assert_eq!(Combine::unpack(c.pack()), c);
    c.set(0x8571, 0x86AF as f32); // DOT3_RGBA
    c.set(0x8572, 0x84E7 as f32); // COMBINE_ALPHA SUBTRACT
    c.set(0x8582, 0x84C3 as f32); // SRC2_RGB = TEXTURE3 (crossbar)
    c.set(0x859A, 0x0303 as f32); // OPERAND2_ALPHA = ONE_MINUS_SRC_ALPHA
    c.set(0x8573, 4.0);
    c.set(0x0D1C, 2.0);
    assert_eq!(Combine::unpack(c.pack()), c);
    let before = c;
    c.set(0x8572, 0x86AE as f32); // DOT3 is not an alpha function
    c.set(0x8598, 0x0300 as f32); // SRC_COLOR is not an alpha operand
    c.set(0x8573, 3.0); // scales are 1, 2, 4
    c.set(0x8580, 0x1234 as f32);
    assert_eq!(c, before);
    // SRC2_RGB names unit 3's texture only when that unit is enabled
    c.set(0x8571, 0x8575 as f32); // INTERPOLATE reads argument 2
    assert!(c.glsl(0, &[0, 3]).contains("t3"));
    assert!(!c.glsl(0, &[0]).contains("t3"));
}
