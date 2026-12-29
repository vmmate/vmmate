//! The fixed-function pipeline over 4.1 core (docs/designs/gl-compat.md, steps 2-3 and 6).
//!
//! State lives here, per context: matrix stacks, current vertex values (colour, normal,
//! texture coordinates), texture units with their environment mode, alpha test, fog,
//! per-vertex lighting, shade model. Drawing with no program bound runs a GLSL program
//! generated from that state (a 64-bit key: texture env per unit, alpha function, fog mode,
//! lights, colour material, flat shading), compiled once per key and cached. Apps' own
//! legacy GLSL reaches the same state through the built-ins `glsl.rs` declares (the
//! uniform names are shared, so one upload path serves both).
//!
//! Fixed-function arrays are generic attributes with NVIDIA's aliasing, which many legacy
//! apps already assume: vertex 0, normal 2, colour 3, secondary colour 4, fog coordinate 5,
//! texture coordinates 8-15. So `glVertexPointer` & co. ride on the client-array machinery
//! of `glcompat.rs` (streamed at draw time), and disabled arrays read the current value.
//!
//! Immediate mode (`glBegin`/`glEnd`) collects vertices into a reused buffer and draws
//! them at `glEnd` from the streaming ring through a private vertex array; quads, quad
//! strips and polygons become indexed triangles (keeping GL's provoking vertex), and lines
//! wider than one pixel become quads expanded on the CPU in clip space. Display lists
//! record the calls this layer implements (immediate mode, matrices, fixed-function state,
//! texture binds, common raster state) and replay them.
//!
//! Hot paths do not allocate: vertex, index and command buffers only grow.

use super::ffmath::{self, IDENTITY, Mat};
use super::*;
use std::collections::HashMap;

#[link(name = "OpenGL", kind = "framework")]
unsafe extern "C" {
    fn glUseProgram(p: GLuint);
    fn glCreateShader(ty: GLenum) -> GLuint;
    fn glCompileShader(s: GLuint);
    fn glCreateProgram() -> GLuint;
    fn glAttachShader(p: GLuint, s: GLuint);
    fn glDeleteShader(s: GLuint);
    fn glDeleteProgram(p: GLuint);
    fn glLinkProgram(p: GLuint);
    fn glGetProgramiv(p: GLuint, pname: GLenum, out: *mut GLint);
    fn glGetShaderInfoLog(s: GLuint, max: GLsizei, len: *mut GLsizei, log: *mut u8);
    fn glGetProgramInfoLog(p: GLuint, max: GLsizei, len: *mut GLsizei, log: *mut u8);
    fn glGetUniformLocation(p: GLuint, name: *const u8) -> GLint;
    fn glUniform1i(loc: GLint, v: GLint);
    fn glUniform1f(loc: GLint, v: f32);
    fn glUniform4fv(loc: GLint, n: GLsizei, v: *const f32);
    fn glUniformMatrix3fv(loc: GLint, n: GLsizei, transpose: GLboolean, v: *const f32);
    fn glUniformMatrix4fv(loc: GLint, n: GLsizei, transpose: GLboolean, v: *const f32);
    fn glVertexAttrib4fv(index: GLuint, v: *const f32);
    fn glEnable(cap: GLenum);
    fn glDisable(cap: GLenum);
    fn glActiveTexture(unit: GLenum);
    fn glBindTexture(target: GLenum, id: GLuint);
    fn glBlendFunc(s: GLenum, d: GLenum);
    fn glDepthFunc(f: GLenum);
    fn glDepthMask(on: GLboolean);
    fn glCullFace(mode: GLenum);
    fn glFrontFace(mode: GLenum);
}

/// Texture units with fixed-function texturing; texture coordinate sets (arrays,
/// `gl_TexCoord[]`, `gl_MultiTexCoord*`, texture matrices for shaders).
pub(super) const UNITS: usize = 4;

/// Program key bits naming a unit's combiner set-up (bit 41 + 5 per unit, after the base
/// format classes at 33..41): an index into the context's `combos`.
const COMBO_SHIFT: u32 = 41;
const COMBO_BITS: u32 = 5;
const COMBO_MASK: u64 = (1 << COMBO_BITS) - 1;
const COMBOS_MAX: usize = 1 << COMBO_BITS;

/// One unit's GL_COMBINE state (GL 1.3 / ARB_texture_env_combine, ARB_texture_env_dot3,
/// ARB_texture_env_crossbar; EXT_texture_env_dot3's names too).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Combine {
    rgb: u8,
    alpha: u8,
    src_rgb: [u8; 3],
    src_a: [u8; 3],
    op_rgb: [u8; 3],
    op_a: [u8; 3],
    /// log2 of GL_RGB_SCALE / GL_ALPHA_SCALE (1, 2, 4).
    rgb_scale: u8,
    alpha_scale: u8,
}

// Combiner function codes.
const F_REPLACE: u8 = 0;
const F_MODULATE: u8 = 1;
const F_ADD: u8 = 2;
const F_ADD_SIGNED: u8 = 3;
const F_INTERPOLATE: u8 = 4;
const F_SUBTRACT: u8 = 5;
const F_DOT3_RGB: u8 = 6;
const F_DOT3_RGBA: u8 = 7;
// Combiner source codes: 0..3 are TEXTURE0..3 (crossbar), then these.
const S_TEXTURE: u8 = 4;
const S_CONSTANT: u8 = 5;
const S_PRIMARY: u8 = 6;
const S_PREVIOUS: u8 = 7;

impl Combine {
    /// GL's initial state: MODULATE(TEXTURE, PREVIOUS); argument 2 is the constant's alpha.
    pub(super) const DEFAULT: Self = Self {
        rgb: F_MODULATE,
        alpha: F_MODULATE,
        src_rgb: [S_TEXTURE, S_PREVIOUS, S_CONSTANT],
        src_a: [S_TEXTURE, S_PREVIOUS, S_CONSTANT],
        op_rgb: [0, 0, 2],
        op_a: [2, 2, 2],
        rgb_scale: 0,
        alpha_scale: 0,
    };

    /// glTexEnv of a combiner parameter; an invalid value is ignored (GL_INVALID_ENUM).
    pub(super) fn set(&mut self, pname: GLenum, v: f32) {
        let e = v as GLenum;
        let func = |alpha: bool| -> Option<u8> {
            Some(match e {
                0x1E01 => F_REPLACE,
                0x2100 => F_MODULATE,
                0x0104 => F_ADD,
                0x8574 => F_ADD_SIGNED,
                0x8575 => F_INTERPOLATE,
                0x84E7 => F_SUBTRACT,
                0x86AE | 0x8740 if !alpha => F_DOT3_RGB,
                0x86AF | 0x8741 if !alpha => F_DOT3_RGBA,
                _ => return None,
            })
        };
        let source = || -> Option<u8> {
            Some(match e {
                0x1702 => S_TEXTURE,
                0x8576 => S_CONSTANT,
                0x8577 => S_PRIMARY,
                0x8578 => S_PREVIOUS,
                t if (0x84C0..0x84C0 + UNITS as GLenum).contains(&t) => (t - 0x84C0) as u8,
                _ => return None,
            })
        };
        let scale = || {
            if v == 1.0 {
                Some(0)
            } else if v == 2.0 {
                Some(1)
            } else if v == 4.0 {
                Some(2)
            } else {
                None
            }
        };
        match pname {
            GL_COMBINE_RGB => self.rgb = func(false).unwrap_or(self.rgb),
            GL_COMBINE_ALPHA => self.alpha = func(true).unwrap_or(self.alpha),
            GL_RGB_SCALE => self.rgb_scale = scale().unwrap_or(self.rgb_scale),
            GL_ALPHA_SCALE => self.alpha_scale = scale().unwrap_or(self.alpha_scale),
            p if (GL_SRC0_RGB..GL_SRC0_RGB + 3).contains(&p) => {
                let i = (p - GL_SRC0_RGB) as usize;
                self.src_rgb[i] = source().unwrap_or(self.src_rgb[i]);
            }
            p if (GL_SRC0_ALPHA..GL_SRC0_ALPHA + 3).contains(&p) => {
                let i = (p - GL_SRC0_ALPHA) as usize;
                self.src_a[i] = source().unwrap_or(self.src_a[i]);
            }
            p if (GL_OPERAND0_RGB..GL_OPERAND0_RGB + 3).contains(&p)
                && (0x0300..=0x0303).contains(&e) =>
            {
                self.op_rgb[(p - GL_OPERAND0_RGB) as usize] = (e - 0x0300) as u8;
            }
            p if (GL_OPERAND0_ALPHA..GL_OPERAND0_ALPHA + 3).contains(&p)
                && (0x0302..=0x0303).contains(&e) =>
            {
                self.op_a[(p - GL_OPERAND0_ALPHA) as usize] = (e - 0x0300) as u8;
            }
            _ => {}
        }
    }

    /// 3 + 3 + 6 * 3 + 6 * 2 + 2 + 2 = 40 bits.
    pub(super) fn pack(&self) -> u64 {
        let mut v = u64::from(self.rgb) | u64::from(self.alpha) << 3;
        let mut sh = 6;
        for x in self.src_rgb.iter().chain(&self.src_a) {
            v |= u64::from(*x & 7) << sh;
            sh += 3;
        }
        for x in self.op_rgb.iter().chain(&self.op_a) {
            v |= u64::from(*x & 3) << sh;
            sh += 2;
        }
        v | u64::from(self.rgb_scale & 3) << sh | u64::from(self.alpha_scale & 3) << (sh + 2)
    }

    pub(super) fn unpack(v: u64) -> Self {
        let f = |sh: usize, bits: u32| ((v >> sh) & ((1 << bits) - 1)) as u8;
        let mut c = Self {
            rgb: f(0, 3),
            alpha: f(3, 3),
            ..Self::DEFAULT
        };
        for i in 0..3 {
            c.src_rgb[i] = f(6 + 3 * i, 3);
            c.src_a[i] = f(15 + 3 * i, 3);
            c.op_rgb[i] = f(24 + 2 * i, 2);
            c.op_a[i] = f(30 + 2 * i, 2);
        }
        c.rgb_scale = f(36, 2);
        c.alpha_scale = f(38, 2);
        c
    }

    /// The GLSL expression (a vec4) of unit `u`'s combiner: `c` is the previous unit's
    /// colour, `t#` the sampled textures of the enabled `units`, `v_color` the primary one.
    pub(super) fn glsl(&self, u: usize, units: &[usize]) -> String {
        let src = |s: u8| -> String {
            match s {
                S_TEXTURE => format!("t{u}"),
                S_CONSTANT => format!("vmm_TextureEnvColor[{u}]"),
                S_PRIMARY => "v_color".into(),
                S_PREVIOUS => "c".into(),
                // crossbar: another unit's texture (a unit without one is undefined in GL)
                n if units.contains(&usize::from(n)) => format!("t{n}"),
                _ => "vec4(1.0)".into(),
            }
        };
        let arg_rgb = |i: usize| -> String {
            let x = src(self.src_rgb[i]);
            match self.op_rgb[i] {
                0 => format!("{x}.rgb"),
                1 => format!("(1.0 - {x}.rgb)"),
                2 => format!("vec3({x}.a)"),
                _ => format!("vec3(1.0 - {x}.a)"),
            }
        };
        let arg_a = |i: usize| -> String {
            let x = src(self.src_a[i]);
            if self.op_a[i] == 3 {
                format!("(1.0 - {x}.a)")
            } else {
                format!("{x}.a")
            }
        };
        let combine = |f: u8, a: &dyn Fn(usize) -> String, half: &str| -> String {
            match f {
                F_REPLACE => a(0),
                F_ADD => format!("({} + {})", a(0), a(1)),
                F_ADD_SIGNED => format!("({} + {} - {half})", a(0), a(1)),
                F_INTERPOLATE => format!("mix({}, {}, {})", a(1), a(0), a(2)),
                F_SUBTRACT => format!("({} - {})", a(0), a(1)),
                _ => format!("({} * {})", a(0), a(1)),
            }
        };
        let dot = format!("(4.0 * dot({} - 0.5, {} - 0.5))", arg_rgb(0), arg_rgb(1));
        let rs = f32::from(1u8 << self.rgb_scale);
        let (rgb, a, as_) = match self.rgb {
            F_DOT3_RGB => (
                format!("vec3({dot})"),
                combine(self.alpha, &arg_a, "0.5"),
                f32::from(1u8 << self.alpha_scale),
            ),
            // DOT3_RGBA: the dot product in alpha too, COMBINE_ALPHA ignored
            F_DOT3_RGBA => (format!("vec3({dot})"), dot.clone(), rs),
            f => (
                combine(f, &arg_rgb, "vec3(0.5)"),
                combine(self.alpha, &arg_a, "0.5"),
                f32::from(1u8 << self.alpha_scale),
            ),
        };
        format!("vec4(clamp({rgb} * {rs:.1}, 0.0, 1.0), clamp({a} * {as_:.1}, 0.0, 1.0))")
    }
}
pub(super) const COORDS: usize = 8;
const LIGHTS: usize = 8;
/// Units carried per immediate-mode vertex (the rest read the current value).
const IMM_UNITS: usize = 2;

pub(super) const A_VERTEX: GLuint = 0;
pub(super) const A_NORMAL: GLuint = 2;
pub(super) const A_COLOR: GLuint = 3;
pub(super) const A_SECONDARY: GLuint = 4;
pub(super) const A_FOG: GLuint = 5;
pub(super) const A_TEX: GLuint = 8;

pub(super) const GL_LINES: GLenum = 1;
pub(super) const GL_LINE_LOOP: GLenum = 2;
pub(super) const GL_LINE_STRIP: GLenum = 3;
pub(super) const GL_TRIANGLES: GLenum = 4;
pub(super) const GL_QUADS: GLenum = 7;
pub(super) const GL_QUAD_STRIP: GLenum = 8;
pub(super) const GL_POLYGON: GLenum = 9;

const GL_MODELVIEW: GLenum = 0x1700;
const GL_PROJECTION: GLenum = 0x1701;
const GL_TEXTURE: GLenum = 0x1702;
const GL_TEXTURE0: GLenum = 0x84C0;
const GL_TEXTURE_2D: GLenum = 0x0DE1;
const GL_ALPHA_TEST: GLenum = 0x0BC0;
const GL_FOG: GLenum = 0x0B60;
const GL_LIGHTING: GLenum = 0x0B50;
const GL_LIGHT0: GLenum = 0x4000;
const GL_COLOR_MATERIAL: GLenum = 0x0B57;
const GL_NORMALIZE: GLenum = 0x0BA1;
const GL_RESCALE_NORMAL: GLenum = 0x803A;
const GL_FLAT: GLenum = 0x1D00;
const GL_TEXTURE_ENV: GLenum = 0x2300;
const GL_TEXTURE_ENV_MODE: GLenum = 0x2200;
const GL_TEXTURE_ENV_COLOR: GLenum = 0x2201;
const GL_MODULATE: GLenum = 0x2100;
// GL 1.3 texture combiners (ARB_texture_env_combine, _dot3, _crossbar)
const GL_COMBINE: GLenum = 0x8570;
const GL_COMBINE_RGB: GLenum = 0x8571;
const GL_COMBINE_ALPHA: GLenum = 0x8572;
const GL_RGB_SCALE: GLenum = 0x8573;
const GL_ALPHA_SCALE: GLenum = 0x0D1C;
const GL_SRC0_RGB: GLenum = 0x8580;
const GL_SRC0_ALPHA: GLenum = 0x8588;
const GL_OPERAND0_RGB: GLenum = 0x8590;
const GL_OPERAND0_ALPHA: GLenum = 0x8598;
const GL_FOG_MODE: GLenum = 0x0B65;
const GL_FOG_DENSITY: GLenum = 0x0B62;
const GL_FOG_START: GLenum = 0x0B63;
const GL_FOG_END: GLenum = 0x0B64;
const GL_FOG_COLOR: GLenum = 0x0B66;
const GL_LINEAR: GLenum = 0x2601;
const GL_EXP: GLenum = 0x0800;
const GL_EXP2: GLenum = 0x0801;
const GL_AMBIENT: GLenum = 0x1200;
const GL_DIFFUSE: GLenum = 0x1201;
const GL_SPECULAR: GLenum = 0x1202;
const GL_POSITION: GLenum = 0x1203;
const GL_CONSTANT_ATTENUATION: GLenum = 0x1207;
const GL_LINEAR_ATTENUATION: GLenum = 0x1208;
const GL_QUADRATIC_ATTENUATION: GLenum = 0x1209;
const GL_EMISSION: GLenum = 0x1600;
const GL_SHININESS: GLenum = 0x1601;
const GL_AMBIENT_AND_DIFFUSE: GLenum = 0x1602;
const GL_LIGHT_MODEL_AMBIENT: GLenum = 0x0B53;
const GL_LIGHT_MODEL_LOCAL_VIEWER: GLenum = 0x0B51;
const GL_LIGHT_MODEL_TWO_SIDE: GLenum = 0x0B52;
const GL_BACK: GLenum = 0x0405;
const GL_COMPILE_AND_EXECUTE: GLenum = 0x1301;
const GL_VIEWPORT: GLenum = 0x0BA2;
const GL_ELEMENT_ARRAY_BUFFER_BINDING: GLenum = 0x8895;

/// Capabilities that exist only in compatibility profiles and are accepted without effect
/// (they would be INVALID_ENUM on core): glIsEnabled still reports them.
const IGNORED_CAPS: [GLenum; 15] = [
    0x0DE0, // TEXTURE_1D
    0x0C60, 0x0C61, 0x0C62, 0x0C63, // TEXTURE_GEN_S/T/R/Q (texture coordinate generation)
    0x0B24, // LINE_STIPPLE
    0x0B42, // POLYGON_STIPPLE
    0x0B10, // POINT_SMOOTH
    0x8458, // COLOR_SUM
    0x8861, // POINT_SPRITE
    0x0D80, // AUTO_NORMAL
    0x8513, // TEXTURE_CUBE_MAP (fixed-function cube maps)
    0x806F, // TEXTURE_3D
    0x0BF1, // INDEX_LOGIC_OP
    0x0DB0, // MAP1_COLOR_4
];

#[derive(Clone, Copy)]
struct Stack<const N: usize> {
    m: [Mat; N],
    top: usize,
}

impl<const N: usize> Stack<N> {
    fn new() -> Self {
        Self {
            m: [IDENTITY; N],
            top: 0,
        }
    }
    fn cur(&self) -> &Mat {
        &self.m[self.top]
    }
    fn cur_mut(&mut self) -> &mut Mat {
        &mut self.m[self.top]
    }
    fn push(&mut self) {
        if self.top + 1 < N {
            self.m[self.top + 1] = self.m[self.top];
            self.top += 1;
        }
    }
    fn pop(&mut self) {
        self.top = self.top.saturating_sub(1);
    }
}

/// One immediate-mode vertex, as streamed (76 bytes).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct ImmVertex {
    pos: [f32; 4],
    color: [f32; 4],
    normal: [f32; 3],
    tex: [[f32; 4]; IMM_UNITS],
}

#[derive(Clone, Copy)]
struct Light {
    ambient: [f32; 4],
    diffuse: [f32; 4],
    specular: [f32; 4],
    position: [f32; 4],
    attenuation: [f32; 3],
}

#[derive(Clone, Copy)]
struct Material {
    emission: [f32; 4],
    ambient: [f32; 4],
    diffuse: [f32; 4],
    specular: [f32; 4],
    shininess: f32,
}

// Uniform slots shared by generated programs and apps' legacy GLSL (glsl.rs).
const S_MVP: usize = 0;
const S_MV: usize = 1;
const S_PROJ: usize = 2;
const S_NORMAL: usize = 3;
const S_TEXMAT: usize = 4; // COORDS of them
const S_ENVCOLOR: usize = S_TEXMAT + COORDS; // UNITS
const S_ALPHAREF: usize = S_ENVCOLOR + UNITS;
const S_FOG: usize = S_ALPHAREF + 1; // color, density, start, end, scale
const S_SCENE: usize = S_FOG + 5;
const S_MAT: usize = S_SCENE + 1; // emission, ambient, diffuse, specular, shininess
const S_LIGHT: usize = S_MAT + 5; // LIGHTS x (ambient, diffuse, specular, position, c, l, q)
const LIGHT_SLOTS: usize = 7;
const S_SAMPLER: usize = S_LIGHT + LIGHTS * LIGHT_SLOTS; // UNITS (set once)
const NSLOTS: usize = S_SAMPLER + UNITS;

type Locs = [GLint; NSLOTS];

fn slot_name(s: usize) -> String {
    const FOG: [&str; 5] = ["color", "density", "start", "end", "scale"];
    const MAT: [&str; 5] = ["emission", "ambient", "diffuse", "specular", "shininess"];
    const LIGHT: [&str; LIGHT_SLOTS] = [
        "ambient",
        "diffuse",
        "specular",
        "position",
        "constantAttenuation",
        "linearAttenuation",
        "quadraticAttenuation",
    ];
    match s {
        S_MVP => "vmm_ModelViewProjectionMatrix".into(),
        S_MV => "vmm_ModelViewMatrix".into(),
        S_PROJ => "vmm_ProjectionMatrix".into(),
        S_NORMAL => "vmm_NormalMatrix".into(),
        s if s < S_ENVCOLOR => format!("vmm_TextureMatrix[{}]", s - S_TEXMAT),
        s if s < S_ALPHAREF => format!("vmm_TextureEnvColor[{}]", s - S_ENVCOLOR),
        S_ALPHAREF => "vmm_AlphaRef".into(),
        s if s < S_SCENE => format!("vmm_Fog.{}", FOG[s - S_FOG]),
        S_SCENE => "vmm_LightModel.ambient".into(),
        s if s < S_LIGHT => format!("vmm_FrontMaterial.{}", MAT[s - S_MAT]),
        s if s < S_SAMPLER => {
            let (l, m) = ((s - S_LIGHT) / LIGHT_SLOTS, (s - S_LIGHT) % LIGHT_SLOTS);
            format!("vmm_LightSource[{l}].{}", LIGHT[m])
        }
        s => format!("vmm_Texture{}", s - S_SAMPLER),
    }
}

/// A linked program the layer feeds: a generated fixed-function one (by key) or an app
/// program whose legacy GLSL uses fixed-function built-ins.
struct Program {
    key: u64,
    prog: GLuint,
    locs: Box<Locs>,
    mat_seen: u64,
    state_seen: u64,
}

impl Program {
    /// Look up the layer's uniforms in linked program `prog` (None: it uses none).
    fn new(key: u64, prog: GLuint) -> Option<Self> {
        let mut locs = Box::new([-1; NSLOTS]);
        let mut any = false;
        for (s, l) in locs.iter_mut().enumerate() {
            let mut name = slot_name(s).into_bytes();
            name.push(0);
            // SAFETY: a context is current; name is NUL-terminated.
            *l = unsafe { glGetUniformLocation(prog, name.as_ptr()) };
            any |= *l >= 0;
        }
        any.then_some(Self {
            key,
            prog,
            locs,
            mat_seen: 0,
            state_seen: 0,
        })
    }
}

/// A recorded display-list command (also how every fixed-function call executes).
#[derive(Clone, Copy)]
pub(super) enum Cmd {
    Begin(GLenum),
    End,
    Vertex([f32; 4]),
    Color([f32; 4]),
    Normal([f32; 3]),
    TexCoord(u8, [f32; 4]),
    MatrixMode(GLenum),
    LoadIdentity,
    Load(Mat),
    Mult(Mat),
    Push,
    Pop,
    Enable(GLenum, bool),
    TexEnv(GLenum, GLenum, [f32; 4]),
    AlphaFunc(GLenum, f32),
    ShadeModel(GLenum),
    Fog(GLenum, [f32; 4]),
    Light(GLenum, GLenum, [f32; 4]),
    LightModel(GLenum, [f32; 4]),
    Material(GLenum, GLenum, [f32; 4]),
    ColorMaterial(GLenum, GLenum),
    LineWidth(f32),
    ActiveTexture(GLenum),
    BindTexture(GLenum, GLuint),
    BlendFunc(GLenum, GLenum),
    DepthFunc(GLenum),
    DepthMask(GLboolean),
    CullFace(GLenum),
    FrontFace(GLenum),
    CallList(GLuint),
    /// glRasterPos (object coordinates; transformed with the matrices and viewport current
    /// when it executes, also from a display list).
    RasterPos([f32; 4]),
    /// glWindowPos (window coordinates, w kept: glWindowPos4*MESA).
    WindowPos([f32; 4]),
    PixelZoom([f32; 2]),
}

/// The list being compiled.
struct Compiling {
    name: GLuint,
    execute: bool,
    cmds: Vec<Cmd>,
}

/// Per-context fixed-function state.
pub(super) struct Ff {
    matrix_mode: GLenum,
    modelview: Stack<32>,
    projection: Stack<8>,
    texture: [Stack<8>; UNITS],
    /// Server-side active texture unit (glActiveTexture) and client-side one.
    active: usize,
    client_unit: usize,
    color: [f32; 4],
    normal: [f32; 3],
    tex: [[f32; 4]; COORDS],
    /// Attributes whose current value changed since it was last given to GL.
    cur_dirty: u32,
    tex2d: u8,
    env_mode: [GLenum; UNITS],
    env_color: [[f32; 4]; UNITS],
    /// GL_COMBINE state per unit (used while its mode is GL_COMBINE).
    combine: [Combine; UNITS],
    /// Packed combiner set-ups seen in this context ([`Combine::pack`]); a program key names
    /// one by its index (5 bits per unit).
    combos: Vec<u64>,
    alpha_test: bool,
    alpha_func: GLenum,
    alpha_ref: f32,
    fog: bool,
    fog_mode: GLenum,
    fog_density: f32,
    fog_start: f32,
    fog_end: f32,
    fog_color: [f32; 4],
    lighting: bool,
    lights_on: u8,
    lights: [Light; LIGHTS],
    scene_ambient: [f32; 4],
    /// GL_LIGHT_MODEL_LOCAL_VIEWER / TWO_SIDE: kept for queries (and wglCopyContext /
    /// wglShareLists, which re-apply them); lighting itself is one-sided, infinite viewer.
    light_model_local_viewer: bool,
    light_model_two_side: bool,
    /// The current raster position in window coordinates (x, y, z, w) and whether it is
    /// valid (glRasterPos / glWindowPos), and the pixel zoom: what glDrawPixels and
    /// glCopyPixels (gl.rs, emulated over core) place their images by.
    raster: [f32; 4],
    raster_valid: bool,
    zoom: [f32; 2],
    material: Material,
    color_material: bool,
    color_material_mode: GLenum,
    normalize: bool,
    flat: bool,
    ignored_caps: u32,
    pub(super) line_width: f32,
    key_dirty: bool,
    key: u64,
    programs: Vec<Program>,
    /// App programs with fixed-function built-ins, and the bound one's index.
    user: Vec<Program>,
    user_cur: usize,
    pub(super) app_program: GLuint,
    real_program: GLuint,
    mat_serial: u64,
    state_serial: u64,
    mvp: Mat,
    mvp_serial: u64,
    /// The fixed-function program has run (its current-value defaults are set).
    ff_used: bool,
    begin: Option<GLenum>,
    imm: Vec<ImmVertex>,
    imm2: Vec<ImmVertex>,
    idx: Vec<u32>,
    idx2: Vec<u32>,
    imm_vao: GLuint,
    imm_vao_ebo: GLuint,
    /// GL_TEXTURE_2D binding per unit, the bound textures' base-format classes (tex.rs),
    /// and the classes of textures that are not RGBA.
    bound2d: [GLuint; UNITS],
    unit_class: [u8; UNITS],
    tex_class: HashMap<GLuint, u8>,
    lists: HashMap<GLuint, Vec<Cmd>>,
    compiling: Option<Compiling>,
    list_base: GLuint,
    next_list: GLuint,
    call_depth: u32,
}

const OFF: usize = usize::MAX;

impl Ff {
    pub(super) fn new() -> Self {
        let light = |i: usize| Light {
            ambient: [0.0, 0.0, 0.0, 1.0],
            diffuse: if i == 0 {
                [1.0; 4]
            } else {
                [0.0, 0.0, 0.0, 1.0]
            },
            specular: if i == 0 {
                [1.0; 4]
            } else {
                [0.0, 0.0, 0.0, 1.0]
            },
            position: [0.0, 0.0, 1.0, 0.0],
            attenuation: [1.0, 0.0, 0.0],
        };
        Self {
            matrix_mode: GL_MODELVIEW,
            modelview: Stack::new(),
            projection: Stack::new(),
            texture: [Stack::new(); UNITS],
            active: 0,
            client_unit: 0,
            color: [1.0; 4],
            normal: [0.0, 0.0, 1.0],
            tex: [[0.0, 0.0, 0.0, 1.0]; COORDS],
            cur_dirty: 0,
            tex2d: 0,
            env_mode: [GL_MODULATE; UNITS],
            env_color: [[0.0; 4]; UNITS],
            combine: [Combine::DEFAULT; UNITS],
            combos: Vec::new(),
            alpha_test: false,
            alpha_func: 0x0207,
            alpha_ref: 0.0,
            fog: false,
            fog_mode: GL_EXP,
            fog_density: 1.0,
            fog_start: 0.0,
            fog_end: 1.0,
            fog_color: [0.0; 4],
            lighting: false,
            lights_on: 0,
            lights: std::array::from_fn(light),
            scene_ambient: [0.2, 0.2, 0.2, 1.0],
            light_model_local_viewer: false,
            light_model_two_side: false,
            raster: [0.0, 0.0, 0.0, 1.0],
            raster_valid: true,
            zoom: [1.0, 1.0],
            material: Material {
                emission: [0.0, 0.0, 0.0, 1.0],
                ambient: [0.2, 0.2, 0.2, 1.0],
                diffuse: [0.8, 0.8, 0.8, 1.0],
                specular: [0.0, 0.0, 0.0, 1.0],
                shininess: 0.0,
            },
            color_material: false,
            color_material_mode: GL_AMBIENT_AND_DIFFUSE,
            normalize: false,
            flat: false,
            ignored_caps: 0,
            line_width: 1.0,
            key_dirty: true,
            key: 0,
            programs: Vec::new(),
            user: Vec::new(),
            user_cur: OFF,
            app_program: 0,
            real_program: 0,
            mat_serial: 1,
            state_serial: 1,
            mvp: IDENTITY,
            mvp_serial: 0,
            ff_used: false,
            begin: None,
            imm: Vec::new(),
            imm2: Vec::new(),
            idx: Vec::new(),
            idx2: Vec::new(),
            imm_vao: 0,
            imm_vao_ebo: 0,
            bound2d: [0; UNITS],
            unit_class: [0; UNITS],
            tex_class: HashMap::new(),
            lists: HashMap::new(),
            compiling: None,
            list_base: 0,
            next_list: 1,
            call_depth: 0,
        }
    }

    /// The program key of the current state (see the module docs).
    fn compute_key(&mut self) -> u64 {
        let mut k = 0u64;
        for u in 0..UNITS {
            if self.tex2d & (1 << u) != 0 {
                let code: u64 = match self.env_mode[u] {
                    0x1E01 => 2, // REPLACE
                    0x2101 => 3, // DECAL
                    0x0BE2 => 4, // BLEND
                    0x0104 => 5, // ADD
                    GL_COMBINE => match self.combo_index(u) {
                        Some(i) => {
                            k |= i << (COMBO_SHIFT + COMBO_BITS * u as u32);
                            6
                        }
                        None => 1, // past COMBOS_MAX set-ups: approximated by MODULATE
                    },
                    _ => 1, // MODULATE
                };
                k |= code << (3 * u);
                k |= (self.unit_class[u] as u64 & 3) << (33 + 2 * u);
            }
        }
        if self.alpha_test {
            k |= ((self.alpha_func.wrapping_sub(0x0200) as u64 + 1) & 7) << 12;
        }
        if self.fog {
            let code: u64 = match self.fog_mode {
                GL_LINEAR => 1,
                GL_EXP2 => 3,
                _ => 2,
            };
            k |= code << 15;
        }
        if self.lighting {
            k |= 1 << 17;
            k |= (self.lights_on as u64) << 18;
            if self.color_material {
                let code: u64 = match self.color_material_mode {
                    GL_AMBIENT => 1,
                    GL_DIFFUSE => 2,
                    GL_SPECULAR => 3,
                    GL_EMISSION => 4,
                    _ => 0,
                };
                k |= (1 << 26) | (code << 27);
            }
            if self.normalize {
                k |= 1 << 30;
            }
        }
        if self.flat {
            k |= 1 << 31;
        }
        k
    }

    /// The index of unit `u`'s combiner set-up in `combos` (interned), None when the
    /// table is full.
    fn combo_index(&mut self, u: usize) -> Option<u64> {
        let packed = self.combine[u].pack();
        if let Some(i) = self.combos.iter().position(|&c| c == packed) {
            return Some(i as u64);
        }
        if self.combos.len() >= COMBOS_MAX {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                eprintln!(
                    "winemagic glcompat: more than {COMBOS_MAX} texture combiner set-ups in one context; further ones are approximated by MODULATE"
                );
            });
            return None;
        }
        self.combos.push(packed);
        Some(self.combos.len() as u64 - 1)
    }

    fn top_mut(&mut self) -> Option<&mut Mat> {
        match self.matrix_mode {
            GL_MODELVIEW => Some(self.modelview.cur_mut()),
            GL_PROJECTION => Some(self.projection.cur_mut()),
            GL_TEXTURE if self.active < UNITS => Some(self.texture[self.active].cur_mut()),
            _ => None, // GL_COLOR (imaging subset) and units without fixed function
        }
    }

    /// While compiling a list: whether calls also execute (GL_COMPILE_AND_EXECUTE).
    pub(super) fn executing(&self) -> bool {
        self.compiling.as_ref().is_none_or(|l| l.execute)
    }

    fn mvp(&mut self) -> Mat {
        if self.mvp_serial != self.mat_serial {
            self.mvp = ffmath::mul(self.projection.cur(), self.modelview.cur());
            self.mvp_serial = self.mat_serial;
        }
        self.mvp
    }

    fn state_changed(&mut self) {
        self.state_serial += 1;
    }

    fn set_cap(&mut self, cap: GLenum, on: bool) -> bool {
        let flag = |b: &mut bool| {
            *b = on;
        };
        match cap {
            GL_TEXTURE_2D => {
                if self.active < UNITS {
                    let bit = 1 << self.active;
                    if on {
                        self.tex2d |= bit;
                    } else {
                        self.tex2d &= !bit;
                    }
                }
            }
            GL_ALPHA_TEST => flag(&mut self.alpha_test),
            GL_FOG => flag(&mut self.fog),
            GL_LIGHTING => flag(&mut self.lighting),
            GL_COLOR_MATERIAL => flag(&mut self.color_material),
            GL_NORMALIZE | GL_RESCALE_NORMAL => flag(&mut self.normalize),
            c if (GL_LIGHT0..GL_LIGHT0 + LIGHTS as GLenum).contains(&c) => {
                let bit = 1 << (c - GL_LIGHT0);
                if on {
                    self.lights_on |= bit;
                } else {
                    self.lights_on &= !bit;
                }
            }
            c => match IGNORED_CAPS.iter().position(|&x| x == c) {
                Some(i) => {
                    if on {
                        self.ignored_caps |= 1 << i;
                    } else {
                        self.ignored_caps &= !(1 << i);
                    }
                    return true;
                }
                None => return false,
            },
        }
        self.key_dirty = true;
        true
    }

    fn is_enabled(&self, cap: GLenum) -> Option<bool> {
        Some(match cap {
            GL_TEXTURE_2D => self.active < UNITS && self.tex2d & (1 << self.active) != 0,
            GL_ALPHA_TEST => self.alpha_test,
            GL_FOG => self.fog,
            GL_LIGHTING => self.lighting,
            GL_COLOR_MATERIAL => self.color_material,
            GL_NORMALIZE | GL_RESCALE_NORMAL => self.normalize,
            c if (GL_LIGHT0..GL_LIGHT0 + LIGHTS as GLenum).contains(&c) => {
                self.lights_on & (1 << (c - GL_LIGHT0)) != 0
            }
            c => {
                let i = IGNORED_CAPS.iter().position(|&x| x == c)?;
                self.ignored_caps & (1 << i) != 0
            }
        })
    }

    /// glRasterPos: object coordinates through the modelview and projection matrices and the
    /// viewport (depth range 0..1) to window coordinates; outside the clip volume the
    /// raster position becomes invalid (glDrawPixels then draws nothing).
    pub(super) fn raster_pos(&mut self, v: [f32; 4], viewport: [i32; 4]) {
        let clip = ffmath::transform(
            self.projection.cur(),
            ffmath::transform(self.modelview.cur(), v),
        );
        let w = clip[3];
        let inside = w > 0.0 && clip[..3].iter().all(|c| c.abs() <= w);
        self.raster_valid = inside;
        if !inside {
            return;
        }
        let ndc = [clip[0] / w, clip[1] / w, clip[2] / w];
        self.raster = [
            viewport[0] as f32 + (ndc[0] + 1.0) * viewport[2] as f32 / 2.0,
            viewport[1] as f32 + (ndc[1] + 1.0) * viewport[3] as f32 / 2.0,
            (ndc[2] + 1.0) / 2.0,
            w,
        ];
    }

    /// glWindowPos: window coordinates directly; always valid.
    pub(super) fn window_pos(&mut self, v: [f32; 4]) {
        self.raster = v;
        self.raster_valid = true;
    }

    pub(super) fn pixel_zoom(&mut self, x: f32, y: f32) {
        self.zoom = [x, y];
    }

    /// The raster position (window x, y), whether it is valid, and the pixel zoom.
    pub(super) fn raster(&self) -> ([f32; 2], bool, [f32; 2]) {
        (
            [self.raster[0], self.raster[1]],
            self.raster_valid,
            self.zoom,
        )
    }

    /// Fixed-function queries (glGet*): values and how many.
    pub(super) fn get(&self, pname: GLenum, out: &mut [f64; 16]) -> Option<usize> {
        let put4 = |out: &mut [f64; 16], v: &[f32]| {
            for (o, x) in out.iter_mut().zip(v) {
                *o = *x as f64;
            }
            v.len()
        };
        let unit = self.active.min(UNITS - 1);
        Some(match pname {
            0x0BA0 => {
                out[0] = self.matrix_mode as f64;
                1
            }
            0x0BA6 => put4(out, self.modelview.cur()),
            0x0BA7 => put4(out, self.projection.cur()),
            0x0BA8 => put4(out, self.texture[unit].cur()),
            0x0BA3 => {
                out[0] = (self.modelview.top + 1) as f64;
                1
            }
            0x0BA4 => {
                out[0] = (self.projection.top + 1) as f64;
                1
            }
            0x0BA5 => {
                out[0] = (self.texture[unit].top + 1) as f64;
                1
            }
            0x0D36 => {
                out[0] = 32.0;
                1
            }
            0x0D38 | 0x0D39 => {
                out[0] = 8.0;
                1
            }
            0x84E2 => {
                out[0] = UNITS as f64; // MAX_TEXTURE_UNITS
                1
            }
            0x8871 => {
                out[0] = COORDS as f64; // MAX_TEXTURE_COORDS
                1
            }
            0x0D31 => {
                out[0] = LIGHTS as f64;
                1
            }
            0x84E1 => {
                out[0] = (GL_TEXTURE0 as usize + self.client_unit) as f64;
                1
            }
            GL_LIGHT_MODEL_AMBIENT => put4(out, &self.scene_ambient),
            0x0B07 => put4(out, &self.raster), // CURRENT_RASTER_POSITION
            0x0B08 => {
                out[0] = f64::from(u8::from(self.raster_valid)); // ..._VALID
                1
            }
            0x0D16 => put4(out, &self.zoom[..1]), // ZOOM_X
            0x0D17 => put4(out, &self.zoom[1..]), // ZOOM_Y
            GL_LIGHT_MODEL_LOCAL_VIEWER => {
                out[0] = f64::from(u8::from(self.light_model_local_viewer));
                1
            }
            GL_LIGHT_MODEL_TWO_SIDE => {
                out[0] = f64::from(u8::from(self.light_model_two_side));
                1
            }
            0x0B00 => put4(out, &self.color),
            0x0B02 => put4(out, &self.normal),
            0x0B03 => put4(out, &self.tex[self.active.min(COORDS - 1)]),
            0x0B54 => {
                out[0] = (if self.flat { GL_FLAT } else { GL_FLAT + 1 }) as f64;
                1
            }
            0x0BC1 => {
                out[0] = self.alpha_func as f64;
                1
            }
            0x0BC2 => put4(out, &[self.alpha_ref]),
            GL_FOG_MODE => {
                out[0] = self.fog_mode as f64;
                1
            }
            GL_FOG_DENSITY => put4(out, &[self.fog_density]),
            GL_FOG_START => put4(out, &[self.fog_start]),
            GL_FOG_END => put4(out, &[self.fog_end]),
            GL_FOG_COLOR => put4(out, &self.fog_color),
            0x0B21 => put4(out, &[self.line_width]),
            0x0B32 => {
                out[0] = self.list_base as f64;
                1
            }
            0x0B31 => {
                out[0] = 64.0; // MAX_LIST_NESTING
                1
            }
            0x8B8D => {
                out[0] = self.app_program as f64;
                1
            }
            cap => {
                out[0] = self.is_enabled(cap)? as u8 as f64;
                1
            }
        })
    }

    /// One-time setup of a freshly linked generated program.
    fn build(&mut self, key: u64) -> Option<usize> {
        let (vs, fs) = sources(key, &self.combos);
        // SAFETY: a context is current (draw time).
        let prog = unsafe {
            let p = glCreateProgram();
            for (ty, src) in [(0x8B31, &vs), (0x8B30, &fs)] {
                let s = glCreateShader(ty);
                let (ptr, len) = (src.as_ptr(), src.len() as GLint);
                glShaderSource(s, 1, &ptr, &len);
                glCompileShader(s);
                let mut ok = 0;
                glGetShaderiv(s, 0x8B81, &mut ok);
                if ok == 0 {
                    let mut log = [0u8; 1024];
                    let mut n = 0;
                    glGetShaderInfoLog(s, log.len() as GLsizei, &mut n, log.as_mut_ptr());
                    eprintln!(
                        "winemagic glcompat: fixed-function shader {key:#x} failed: {}",
                        String::from_utf8_lossy(&log[..n.max(0) as usize])
                    );
                }
                glAttachShader(p, s);
                glDeleteShader(s);
            }
            glLinkProgram(p);
            let mut ok = 0;
            glGetProgramiv(p, 0x8B82, &mut ok);
            if ok == 0 {
                let mut log = [0u8; 1024];
                let mut n = 0;
                glGetProgramInfoLog(p, log.len() as GLsizei, &mut n, log.as_mut_ptr());
                eprintln!(
                    "winemagic glcompat: fixed-function program {key:#x} failed to link: {}",
                    String::from_utf8_lossy(&log[..n.max(0) as usize])
                );
                glDeleteProgram(p);
                return None;
            }
            p
        };
        let program = Program::new(key, prog).unwrap_or(Program {
            key,
            prog,
            locs: Box::new([-1; NSLOTS]),
            mat_seen: 0,
            state_seen: 0,
        });
        // SAFETY: as above; samplers name units 0..UNITS once.
        unsafe {
            glUseProgram(prog);
            for u in 0..UNITS {
                if program.locs[S_SAMPLER + u] >= 0 {
                    glUniform1i(program.locs[S_SAMPLER + u], u as GLint);
                }
            }
        }
        self.real_program = prog;
        self.programs.push(program);
        Some(self.programs.len() - 1)
    }

    /// Upload what changed since `p` last saw the state.
    ///
    /// # Safety
    /// A context is current with `p`'s program bound.
    unsafe fn upload(&mut self, p: usize, user: bool) {
        let (mat_serial, state_serial) = (self.mat_serial, self.state_serial);
        let mvp = self.mvp();
        let list = if user {
            &mut self.user
        } else {
            &mut self.programs
        };
        let prog = &mut list[p];
        let l = &*prog.locs;
        // SAFETY: a context is current with p's program bound (contract); every pointer passed
        // covers its uniform's size.
        unsafe {
            if prog.mat_seen != mat_serial {
                prog.mat_seen = mat_serial;
                let m4 = |loc: GLint, m: &Mat| {
                    if loc >= 0 {
                        glUniformMatrix4fv(loc, 1, 0, m.as_ptr());
                    }
                };
                m4(l[S_MVP], &mvp);
                m4(l[S_MV], self.modelview.cur());
                m4(l[S_PROJ], self.projection.cur());
                if l[S_NORMAL] >= 0 {
                    let n = ffmath::normal_matrix(self.modelview.cur());
                    glUniformMatrix3fv(l[S_NORMAL], 1, 0, n.as_ptr());
                }
                for u in 0..COORDS {
                    let m = if u < UNITS {
                        self.texture[u].cur()
                    } else {
                        &IDENTITY
                    };
                    m4(l[S_TEXMAT + u], m);
                }
            }
            if prog.state_seen != state_serial {
                prog.state_seen = state_serial;
                let v4 = |loc: GLint, v: &[f32; 4]| {
                    if loc >= 0 {
                        glUniform4fv(loc, 1, v.as_ptr());
                    }
                };
                let f1 = |loc: GLint, v: f32| {
                    if loc >= 0 {
                        glUniform1f(loc, v);
                    }
                };
                for u in 0..UNITS {
                    v4(l[S_ENVCOLOR + u], &self.env_color[u]);
                }
                f1(l[S_ALPHAREF], self.alpha_ref.clamp(0.0, 1.0));
                v4(l[S_FOG], &self.fog_color);
                f1(l[S_FOG + 1], self.fog_density);
                f1(l[S_FOG + 2], self.fog_start);
                f1(l[S_FOG + 3], self.fog_end);
                let range = self.fog_end - self.fog_start;
                f1(l[S_FOG + 4], if range != 0.0 { 1.0 / range } else { 0.0 });
                v4(l[S_SCENE], &self.scene_ambient);
                let m = &self.material;
                v4(l[S_MAT], &m.emission);
                v4(l[S_MAT + 1], &m.ambient);
                v4(l[S_MAT + 2], &m.diffuse);
                v4(l[S_MAT + 3], &m.specular);
                f1(l[S_MAT + 4], m.shininess);
                for (i, li) in self.lights.iter().enumerate() {
                    let b = S_LIGHT + i * LIGHT_SLOTS;
                    v4(l[b], &li.ambient);
                    v4(l[b + 1], &li.diffuse);
                    v4(l[b + 2], &li.specular);
                    v4(l[b + 3], &li.position);
                    f1(l[b + 4], li.attenuation[0]);
                    f1(l[b + 5], li.attenuation[1]);
                    f1(l[b + 6], li.attenuation[2]);
                }
            }
        }
    }

    /// Hand changed current values (colour, normal, texture coordinates) to GL.
    fn flush_current(&mut self) {
        if self.cur_dirty == 0 {
            return;
        }
        let d = self.cur_dirty;
        self.cur_dirty = 0;
        // SAFETY: a context is current; each pointer holds 4 floats.
        unsafe {
            if d & (1 << A_COLOR) != 0 {
                glVertexAttrib4fv(A_COLOR, self.color.as_ptr());
            }
            if d & (1 << A_NORMAL) != 0 {
                let n = [self.normal[0], self.normal[1], self.normal[2], 1.0];
                glVertexAttrib4fv(A_NORMAL, n.as_ptr());
            }
            for u in 0..COORDS {
                if d & (1 << (A_TEX as usize + u)) != 0 {
                    glVertexAttrib4fv(A_TEX + u as GLuint, self.tex[u].as_ptr());
                }
            }
        }
    }

    /// A program was linked: track it if its GLSL uses the layer's built-ins.
    pub(super) fn linked(&mut self, prog: GLuint) {
        self.user.retain(|p| p.prog != prog);
        let mut ok = 0;
        // SAFETY: a context is current.
        unsafe { glGetProgramiv(prog, 0x8B82, &mut ok) };
        if ok != 0
            && let Some(p) = Program::new(0, prog)
        {
            self.user.push(p);
        }
        self.user_cur = self.user_index(self.app_program);
    }

    fn user_index(&self, prog: GLuint) -> usize {
        if prog == 0 {
            return OFF;
        }
        self.user.iter().position(|p| p.prog == prog).unwrap_or(OFF)
    }

    pub(super) fn use_program(&mut self, prog: GLuint) {
        self.app_program = prog;
        self.real_program = prog;
        self.user_cur = self.user_index(prog);
    }

    pub(super) fn deleted_program(&mut self, prog: GLuint) {
        if let Some(i) = self.user.iter().position(|p| p.prog == prog) {
            self.user.swap_remove(i);
            self.user_cur = self.user_index(self.app_program);
        }
    }

    /// Bind and feed the program for the next draw. False: nothing can draw.
    fn prepare(&mut self, pretransformed: bool) -> bool {
        self.flush_current();
        if self.app_program != 0 {
            if self.real_program != self.app_program {
                // SAFETY: a context is current.
                unsafe { glUseProgram(self.app_program) };
                self.real_program = self.app_program;
            }
            if self.user_cur != OFF {
                // SAFETY: the app's program is bound.
                unsafe { self.upload(self.user_cur, true) };
            }
            return true;
        }
        if !self.ff_used {
            // Generic attributes keep GL's (0, 0, 0, 1) until fixed function is used.
            self.ff_used = true;
            self.cur_dirty = !0;
            self.flush_current();
        }
        if self.key_dirty {
            self.key = self.compute_key();
            self.key_dirty = false;
        }
        let key = self.key | if pretransformed { 1 << 32 } else { 0 };
        let p = match self.programs.iter().position(|p| p.key == key) {
            Some(p) => p,
            None => match self.build(key) {
                Some(p) => p,
                None => {
                    // Remembered, so a broken key is not recompiled every draw.
                    self.programs.push(Program {
                        key,
                        prog: 0,
                        locs: Box::new([-1; NSLOTS]),
                        mat_seen: 0,
                        state_seen: 0,
                    });
                    return false;
                }
            },
        };
        let prog = self.programs[p].prog;
        if prog == 0 {
            return false;
        }
        if self.real_program != prog {
            // SAFETY: a context is current.
            unsafe { glUseProgram(prog) };
            self.real_program = prog;
        }
        // SAFETY: the program is bound.
        unsafe { self.upload(p, false) };
        true
    }
}

/// GLSL for a fixed-function key.
fn sources(key: u64, combos: &[u64]) -> (String, String) {
    use std::fmt::Write;
    let env = |u: usize| (key >> (3 * u)) & 7;
    let class = |u: usize| ((key >> (33 + 2 * u)) & 3) as u8;
    let alpha = (key >> 12) & 7;
    let fog = (key >> 15) & 3;
    let lighting = key & (1 << 17) != 0;
    let lights = (key >> 18) & 0xFF;
    let cm = if key & (1 << 26) != 0 {
        Some((key >> 27) & 7)
    } else {
        None
    };
    let normalize = key & (1 << 30) != 0;
    let flat = if key & (1 << 31) != 0 { "flat " } else { "" };
    let pre = key & (1 << 32) != 0;
    let units: Vec<usize> = (0..UNITS).filter(|&u| env(u) != 0).collect();

    let mut vs = String::from(
        "#version 330\nlayout(location = 0) in vec4 a_vertex;\nlayout(location = 2) in vec3 a_normal;\n\
         layout(location = 3) in vec4 a_color;\n\
         uniform mat4 vmm_ModelViewProjectionMatrix;\nuniform mat4 vmm_ModelViewMatrix;\n\
         uniform mat3 vmm_NormalMatrix;\nuniform mat4 vmm_TextureMatrix[8];\n",
    );
    for &u in &units {
        let _ = writeln!(
            vs,
            "layout(location = {}) in vec4 a_tex{u};\nout vec4 v_tex{u};",
            A_TEX as usize + u
        );
    }
    let _ = writeln!(vs, "{flat}out vec4 v_color;\nout float v_fog;");
    if lighting && !pre {
        vs.push_str(LIGHT_DECLS);
    }
    vs.push_str("void main() {\n");
    if pre {
        vs.push_str("  gl_Position = a_vertex;\n  v_fog = abs(a_vertex.w);\n");
    } else {
        vs.push_str(
            "  gl_Position = vmm_ModelViewProjectionMatrix * a_vertex;\n\
             vec4 eye = vmm_ModelViewMatrix * a_vertex;\n  v_fog = abs(eye.z);\n",
        );
    }
    if lighting && !pre {
        let _ = writeln!(
            vs,
            "  vec3 n = vmm_NormalMatrix * a_normal;{}",
            if normalize { " n = normalize(n);" } else { "" }
        );
        let src = |which: u64, field: &str| {
            if cm == Some(which) || (cm == Some(0) && (which == 1 || which == 2)) {
                "a_color".to_string()
            } else {
                format!("vmm_FrontMaterial.{field}")
            }
        };
        let _ = writeln!(
            vs,
            "  vec4 amb = {}, dif = {}, spe = {}, emi = {};",
            src(1, "ambient"),
            src(2, "diffuse"),
            src(3, "specular"),
            src(4, "emission")
        );
        vs.push_str("  vec3 c = emi.rgb + amb.rgb * vmm_LightModel.ambient.rgb;\n");
        for i in (0..LIGHTS).filter(|i| lights & (1 << i) != 0) {
            let _ = writeln!(
                vs,
                "  {{ vmm_LightSourceParameters s = vmm_LightSource[{i}]; vec3 L; float att = 1.0;\n\
                 if (s.position.w == 0.0) L = normalize(s.position.xyz);\n\
                 else {{ vec3 d = s.position.xyz / s.position.w - eye.xyz / eye.w; float dist = length(d);\n\
                 L = d / dist; att = 1.0 / (s.constantAttenuation + s.linearAttenuation * dist + s.quadraticAttenuation * dist * dist); }}\n\
                 float ndl = max(dot(n, L), 0.0);\n\
                 float ndh = max(dot(n, normalize(L + vec3(0.0, 0.0, 1.0))), 0.0);\n\
                 float sp = (ndl > 0.0 && ndh > 0.0) ? pow(ndh, vmm_FrontMaterial.shininess) : 0.0;\n\
                 c += att * (amb.rgb * s.ambient.rgb + ndl * dif.rgb * s.diffuse.rgb + sp * spe.rgb * s.specular.rgb); }}"
            );
        }
        vs.push_str("  v_color = vec4(clamp(c, 0.0, 1.0), clamp(dif.a, 0.0, 1.0));\n");
    } else {
        vs.push_str("  v_color = a_color;\n");
    }
    for &u in &units {
        let _ = writeln!(vs, "  v_tex{u} = vmm_TextureMatrix[{u}] * a_tex{u};");
    }
    vs.push_str("}\n");

    let mut fs = String::from("#version 330\n");
    let _ = writeln!(fs, "{flat}in vec4 v_color;\nin float v_fog;");
    for &u in &units {
        let _ = writeln!(fs, "in vec4 v_tex{u};\nuniform sampler2D vmm_Texture{u};");
    }
    fs.push_str("uniform vec4 vmm_TextureEnvColor[4];\nuniform float vmm_AlphaRef;\n");
    fs.push_str(FOG_DECL);
    fs.push_str("layout(location = 0) out vec4 vmm_out;\nvoid main() {\n  vec4 c = v_color;\n");
    // every enabled unit is sampled first: a combiner may read another unit's texture
    // (ARB_texture_env_crossbar)
    for &u in &units {
        let _ = writeln!(
            fs,
            "  vec4 t{u} = textureProj(vmm_Texture{u}, v_tex{u}.xyw);"
        );
    }
    for &u in &units {
        // The texture environment by base format (GL 2.1 table 3.22): ALPHA textures keep
        // the fragment colour, RGB/LUMINANCE ones its alpha under REPLACE, INTENSITY
        // blends and adds alpha too.
        let (cl, t) = (class(u), format!("t{u}"));
        let keep_rgb = cl == super::tex::CLASS_ALPHA;
        if env(u) == 6 {
            let i = ((key >> (COMBO_SHIFT + COMBO_BITS * u as u32)) & COMBO_MASK) as usize;
            let c = Combine::unpack(combos.get(i).copied().unwrap_or(0));
            let _ = writeln!(fs, "  c = {};", c.glsl(u, &units));
            continue;
        }
        let (rgb, a) = match env(u) {
            2 => (
                if keep_rgb {
                    "c.rgb".into()
                } else {
                    format!("{t}.rgb")
                },
                if cl == super::tex::CLASS_NO_ALPHA {
                    "c.a".into()
                } else {
                    format!("{t}.a")
                },
            ),
            3 => (format!("mix(c.rgb, {t}.rgb, {t}.a)"), "c.a".into()),
            4 => (
                if keep_rgb {
                    "c.rgb".into()
                } else {
                    format!("mix(c.rgb, vmm_TextureEnvColor[{u}].rgb, {t}.rgb)")
                },
                if cl == super::tex::CLASS_INTENSITY {
                    format!("mix(c.a, vmm_TextureEnvColor[{u}].a, {t}.a)")
                } else {
                    format!("c.a * {t}.a")
                },
            ),
            5 => (
                if keep_rgb {
                    "c.rgb".into()
                } else {
                    format!("min(c.rgb + {t}.rgb, 1.0)")
                },
                if cl == super::tex::CLASS_INTENSITY {
                    format!("min(c.a + {t}.a, 1.0)")
                } else {
                    format!("c.a * {t}.a")
                },
            ),
            _ => (
                if keep_rgb {
                    "c.rgb".into()
                } else {
                    format!("c.rgb * {t}.rgb")
                },
                format!("c.a * {t}.a"),
            ),
        };
        let _ = writeln!(fs, "  c = vec4({rgb}, {a});");
    }
    let test = match alpha {
        1 => Some("false"),
        2 => Some("c.a < vmm_AlphaRef"),
        3 => Some("c.a == vmm_AlphaRef"),
        4 => Some("c.a <= vmm_AlphaRef"),
        5 => Some("c.a > vmm_AlphaRef"),
        6 => Some("c.a != vmm_AlphaRef"),
        7 => Some("c.a >= vmm_AlphaRef"),
        _ => None,
    };
    if let Some(t) = test {
        let _ = writeln!(fs, "  if (!({t})) discard;");
    }
    let f = match fog {
        1 => Some("(vmm_Fog.end - v_fog) * vmm_Fog.scale"),
        2 => Some("exp(-vmm_Fog.density * v_fog)"),
        3 => Some("exp(-(vmm_Fog.density * v_fog) * (vmm_Fog.density * v_fog))"),
        _ => None,
    };
    if let Some(f) = f {
        let _ = writeln!(
            fs,
            "  c.rgb = mix(vmm_Fog.color.rgb, c.rgb, clamp({f}, 0.0, 1.0));"
        );
    }
    fs.push_str("  vmm_out = c;\n}\n");
    (vs, fs)
}

/// Fog uniforms (generated programs and legacy GLSL's gl_Fog).
pub(super) const FOG_DECL: &str = "struct vmm_FogParameters { vec4 color; float density; float start; float end; float scale; };\n\
     uniform vmm_FogParameters vmm_Fog;\n";

/// Light, material and light-model uniforms (generated programs and legacy GLSL).
pub(super) const LIGHT_DECLS: &str = "struct vmm_LightSourceParameters { vec4 ambient; vec4 diffuse; vec4 specular; vec4 position; \
     vec4 halfVector; vec3 spotDirection; float spotExponent; float spotCutoff; float spotCosCutoff; \
     float constantAttenuation; float linearAttenuation; float quadraticAttenuation; };\n\
     uniform vmm_LightSourceParameters vmm_LightSource[8];\n\
     struct vmm_MaterialParameters { vec4 emission; vec4 ambient; vec4 diffuse; vec4 specular; float shininess; };\n\
     uniform vmm_MaterialParameters vmm_FrontMaterial;\n\
     struct vmm_LightModelParameters { vec4 ambient; };\nuniform vmm_LightModelParameters vmm_LightModel;\n";

/// Index list turning `n` vertices of `prim` into triangles (`at(i)` = vertex i's index),
/// with GL's provoking vertex last in each triangle: a quad's 4th vertex, a quad strip
/// quad's 4th (2i+3), a polygon's 1st. False: `prim` needs no conversion.
fn triangulate(prim: GLenum, n: usize, at: impl Fn(usize) -> u32, out: &mut Vec<u32>) -> bool {
    out.clear();
    match prim {
        GL_QUADS => {
            for q in 0..n / 4 {
                let v = |k| at(4 * q + k);
                out.extend_from_slice(&[v(0), v(1), v(3), v(1), v(2), v(3)]);
            }
        }
        GL_QUAD_STRIP => {
            for q in 0..(n.max(2) - 2) / 2 {
                let v = |k| at(2 * q + k);
                out.extend_from_slice(&[v(0), v(1), v(3), v(2), v(0), v(3)]);
            }
        }
        GL_POLYGON => {
            for i in 1..n.saturating_sub(1) {
                out.extend_from_slice(&[at(i), at(i + 1), at(0)]);
            }
        }
        _ => return false,
    }
    true
}

pub(super) fn is_converted(prim: GLenum) -> bool {
    matches!(prim, GL_QUADS | GL_QUAD_STRIP | GL_POLYGON)
}

fn is_line(prim: GLenum) -> bool {
    matches!(prim, GL_LINES | GL_LINE_LOOP | GL_LINE_STRIP)
}

/// Read element `i` of a client array as floats (missing components: 0, 0, 0, 1).
///
/// # Safety
/// `a.ptr` is valid for element `i` (the app's contract).
unsafe fn fetch(a: &ClientAttrib, i: usize) -> [f32; 4] {
    let mut v = [0.0, 0.0, 0.0, 1.0];
    let bgra = a.size == GL_BGRA;
    let n = if bgra { 4 } else { a.size.clamp(1, 4) as usize };
    let p = (a.ptr + i * a.stride()) as *const u8;
    let norm = a.normalized != 0 && !a.integer;
    for (k, out) in v.iter_mut().take(n).enumerate() {
        // SAFETY: per the contract; unaligned reads (interleaved client data).
        *out = unsafe {
            match a.ty {
                0x1406 => p.cast::<f32>().add(k).read_unaligned(),
                0x140A => p.cast::<f64>().add(k).read_unaligned() as f32,
                0x1401 => {
                    let x = *p.add(k) as f32;
                    if norm { x / 255.0 } else { x }
                }
                0x1400 => {
                    let x = *p.cast::<i8>().add(k) as f32;
                    if norm { (x / 127.0).max(-1.0) } else { x }
                }
                0x1403 => {
                    let x = p.cast::<u16>().add(k).read_unaligned() as f32;
                    if norm { x / 65535.0 } else { x }
                }
                0x1402 => {
                    let x = p.cast::<i16>().add(k).read_unaligned() as f32;
                    if norm { (x / 32767.0).max(-1.0) } else { x }
                }
                0x1405 => {
                    let x = p.cast::<u32>().add(k).read_unaligned() as f64;
                    (if norm { x / 4294967295.0 } else { x }) as f32
                }
                0x1404 => {
                    let x = p.cast::<i32>().add(k).read_unaligned() as f64;
                    (if norm {
                        (x / 2147483647.0).max(-1.0)
                    } else {
                        x
                    }) as f32
                }
                _ => 0.0,
            }
        };
    }
    if bgra {
        v.swap(0, 2);
    }
    v
}

impl Compat {
    /// Every fixed-function call goes through here: recorded into the list being
    /// compiled, and executed unless the list is compile-only.
    pub(super) fn run(&mut self, cmd: Cmd) {
        if let Some(l) = self.ff.compiling.as_mut() {
            l.cmds.push(cmd);
            if !l.execute {
                return;
            }
        }
        self.exec(cmd);
    }

    fn exec(&mut self, cmd: Cmd) {
        let ff = &mut self.ff;
        match cmd {
            Cmd::Vertex(p) => {
                if ff.begin.is_some() {
                    let v = ImmVertex {
                        pos: p,
                        color: ff.color,
                        normal: ff.normal,
                        tex: [ff.tex[0], ff.tex[1]],
                    };
                    ff.imm.push(v);
                }
            }
            Cmd::Color(c) => {
                ff.color = c;
                ff.cur_dirty |= 1 << A_COLOR;
            }
            Cmd::Normal(n) => {
                ff.normal = n;
                ff.cur_dirty |= 1 << A_NORMAL;
            }
            Cmd::TexCoord(u, t) => {
                let u = (u as usize).min(COORDS - 1);
                ff.tex[u] = t;
                ff.cur_dirty |= 1 << (A_TEX as usize + u);
            }
            Cmd::Begin(prim) => {
                ff.begin = Some(prim);
                ff.imm.clear();
            }
            Cmd::End => self.end(),
            Cmd::MatrixMode(m) => ff.matrix_mode = m,
            Cmd::LoadIdentity | Cmd::Load(_) | Cmd::Mult(_) => {
                if let Some(top) = ff.top_mut() {
                    *top = match cmd {
                        Cmd::Load(m) => m,
                        Cmd::Mult(m) => ffmath::mul(top, &m),
                        _ => IDENTITY,
                    };
                    ff.mat_serial += 1;
                }
            }
            Cmd::Push | Cmd::Pop => {
                let push = matches!(cmd, Cmd::Push);
                let active = ff.active;
                match ff.matrix_mode {
                    GL_MODELVIEW if push => ff.modelview.push(),
                    GL_MODELVIEW => ff.modelview.pop(),
                    GL_PROJECTION if push => ff.projection.push(),
                    GL_PROJECTION => ff.projection.pop(),
                    GL_TEXTURE if active < UNITS && push => ff.texture[active].push(),
                    GL_TEXTURE if active < UNITS => ff.texture[active].pop(),
                    _ => {}
                }
                ff.mat_serial += 1;
            }
            Cmd::Enable(cap, on) => {
                if !ff.set_cap(cap, on) {
                    // SAFETY: GL's contract.
                    unsafe { if on { glEnable(cap) } else { glDisable(cap) } }
                }
            }
            Cmd::TexEnv(target, pname, v) => {
                if target == GL_TEXTURE_ENV && ff.active < UNITS {
                    match pname {
                        GL_TEXTURE_ENV_MODE => {
                            ff.env_mode[ff.active] = v[0] as GLenum;
                            ff.key_dirty = true;
                        }
                        GL_TEXTURE_ENV_COLOR => {
                            ff.env_color[ff.active] = v;
                            ff.state_changed();
                        }
                        GL_COMBINE_RGB | GL_COMBINE_ALPHA | GL_RGB_SCALE | GL_ALPHA_SCALE => {
                            ff.combine[ff.active].set(pname, v[0]);
                            ff.key_dirty = true;
                        }
                        p if (GL_SRC0_RGB..GL_SRC0_RGB + 3).contains(&p)
                            || (GL_SRC0_ALPHA..GL_SRC0_ALPHA + 3).contains(&p)
                            || (GL_OPERAND0_RGB..GL_OPERAND0_RGB + 3).contains(&p)
                            || (GL_OPERAND0_ALPHA..GL_OPERAND0_ALPHA + 3).contains(&p) =>
                        {
                            ff.combine[ff.active].set(p, v[0]);
                            ff.key_dirty = true;
                        }
                        _ => {}
                    }
                }
            }
            Cmd::AlphaFunc(func, r) => {
                ff.alpha_func = func;
                ff.alpha_ref = r;
                ff.key_dirty = true;
                ff.state_changed();
            }
            Cmd::ShadeModel(m) => {
                ff.flat = m == GL_FLAT;
                ff.key_dirty = true;
            }
            Cmd::Fog(pname, v) => {
                match pname {
                    GL_FOG_MODE => {
                        ff.fog_mode = v[0] as GLenum;
                        ff.key_dirty = true;
                    }
                    GL_FOG_DENSITY => ff.fog_density = v[0],
                    GL_FOG_START => ff.fog_start = v[0],
                    GL_FOG_END => ff.fog_end = v[0],
                    GL_FOG_COLOR => ff.fog_color = v,
                    _ => {}
                }
                ff.state_changed();
            }
            Cmd::Light(light, pname, v) => {
                let i = light.wrapping_sub(GL_LIGHT0) as usize;
                if i < LIGHTS {
                    let mv = *ff.modelview.cur();
                    let l = &mut ff.lights[i];
                    match pname {
                        GL_AMBIENT => l.ambient = v,
                        GL_DIFFUSE => l.diffuse = v,
                        GL_SPECULAR => l.specular = v,
                        // Positions are stored in eye coordinates, as of this call.
                        GL_POSITION => l.position = ffmath::transform(&mv, v),
                        GL_CONSTANT_ATTENUATION => l.attenuation[0] = v[0],
                        GL_LINEAR_ATTENUATION => l.attenuation[1] = v[0],
                        GL_QUADRATIC_ATTENUATION => l.attenuation[2] = v[0],
                        _ => {} // spot lights: not emulated
                    }
                    ff.state_changed();
                }
            }
            Cmd::LightModel(pname, v) => match pname {
                GL_LIGHT_MODEL_AMBIENT => {
                    ff.scene_ambient = v;
                    ff.state_changed();
                }
                GL_LIGHT_MODEL_LOCAL_VIEWER => ff.light_model_local_viewer = v[0] != 0.0,
                GL_LIGHT_MODEL_TWO_SIDE => ff.light_model_two_side = v[0] != 0.0,
                _ => {}
            },
            Cmd::Material(face, pname, v) => {
                if face != GL_BACK {
                    let m = &mut ff.material;
                    match pname {
                        GL_AMBIENT => m.ambient = v,
                        GL_DIFFUSE => m.diffuse = v,
                        GL_SPECULAR => m.specular = v,
                        GL_EMISSION => m.emission = v,
                        GL_SHININESS => m.shininess = v[0],
                        GL_AMBIENT_AND_DIFFUSE => {
                            m.ambient = v;
                            m.diffuse = v;
                        }
                        _ => {}
                    }
                    ff.state_changed();
                }
            }
            Cmd::ColorMaterial(_face, mode) => {
                ff.color_material_mode = mode;
                ff.key_dirty = true;
            }
            Cmd::LineWidth(w) => {
                ff.line_width = w;
                // SAFETY: GL's contract. Core macOS only draws 1-pixel lines (and rejects
                // wider ones); wide lines are expanded into quads at draw time.
                unsafe { glLineWidth(if w > 1.0 { 1.0 } else { w }) };
            }
            Cmd::ActiveTexture(unit) => {
                ff.active = unit.wrapping_sub(GL_TEXTURE0) as usize;
                // SAFETY: GL's contract.
                unsafe { glActiveTexture(unit) };
            }
            Cmd::BindTexture(t, id) => {
                // SAFETY: GL's contract.
                unsafe { glBindTexture(t, id) };
                if t == GL_TEXTURE_2D && ff.active < UNITS {
                    ff.bound2d[ff.active] = id;
                    let cl = if ff.tex_class.is_empty() {
                        0
                    } else {
                        ff.tex_class.get(&id).copied().unwrap_or(0)
                    };
                    if cl != ff.unit_class[ff.active] {
                        ff.unit_class[ff.active] = cl;
                        ff.key_dirty = true;
                    }
                }
            }
            // SAFETY: a Compat runs commands only while its context is current (reached through current());
            // plain enum arguments, GL rejects bad ones with an error.
            Cmd::BlendFunc(s, d) => unsafe { glBlendFunc(s, d) },
            // SAFETY: as above: the context is current; enum argument.
            Cmd::DepthFunc(f) => unsafe { glDepthFunc(f) },
            // SAFETY: as above: the context is current; boolean argument.
            Cmd::DepthMask(m) => unsafe { glDepthMask(m) },
            // SAFETY: as above: the context is current; enum argument.
            Cmd::CullFace(m) => unsafe { glCullFace(m) },
            // SAFETY: as above: the context is current; enum argument.
            Cmd::FrontFace(m) => unsafe { glFrontFace(m) },
            Cmd::CallList(l) => self.call_list(l),
            Cmd::RasterPos(v) => {
                let viewport = super::ffapi::viewport();
                self.ff.raster_pos(v, viewport)
            }
            Cmd::WindowPos(v) => self.ff.window_pos(v),
            Cmd::PixelZoom([x, y]) => self.ff.pixel_zoom(x, y),
        }
    }

    pub(super) fn ff_is_enabled(&self, cap: GLenum) -> Option<bool> {
        self.ff.is_enabled(cap)
    }

    /// Before a draw from arrays (no immediate mode): the program and its uniforms.
    pub(super) fn ff_prepare(&mut self) -> bool {
        self.ff.prepare(false)
    }

    /// glEnd: draw the collected vertices.
    fn end(&mut self) {
        let Some(prim) = self.ff.begin.take() else {
            return;
        };
        let mut verts = std::mem::take(&mut self.ff.imm);
        self.draw_vertices(prim, &verts);
        verts.clear();
        self.ff.imm = verts;
    }

    /// Draw immediate-mode vertices as `prim`: converted to triangles, or to quads for
    /// wide lines.
    fn draw_vertices(&mut self, prim: GLenum, verts: &[ImmVertex]) {
        if verts.is_empty() {
            return;
        }
        let mut idx = std::mem::take(&mut self.ff.idx);
        if self.wide_lines(prim) {
            let mut quads = std::mem::take(&mut self.ff.imm2);
            self.expand_lines(prim, verts.len(), |i| verts[i], &mut quads, &mut idx);
            self.draw_imm(GL_TRIANGLES, &quads, &idx, true);
            self.ff.imm2 = quads;
        } else if triangulate(prim, verts.len(), |i| i as u32, &mut idx) {
            self.draw_imm(GL_TRIANGLES, verts, &idx, false);
        } else {
            idx.clear();
            self.draw_imm(prim, verts, &idx, false);
        }
        self.ff.idx = idx;
    }

    /// Lines wider than 1 drawn by the fixed-function pipeline: expanded on the CPU.
    /// (An app's own shaders get 1-pixel lines: their transform is unknown here.)
    fn wide_lines(&self, prim: GLenum) -> bool {
        is_line(prim) && self.ff.line_width > 1.0 && self.ff.app_program == 0
    }

    /// Expand lines into quads in clip space: each segment becomes a rectangle
    /// `line_width` pixels across (perpendicular to it in window space), with the
    /// endpoints' attributes. Output positions are clip coordinates.
    fn expand_lines(
        &mut self,
        prim: GLenum,
        n: usize,
        vert: impl Fn(usize) -> ImmVertex,
        out: &mut Vec<ImmVertex>,
        idx: &mut Vec<u32>,
    ) {
        out.clear();
        idx.clear();
        let mvp = self.ff.mvp();
        let mut vp = [0; 4];
        // SAFETY: a context is current; GL_VIEWPORT is 4 integers.
        unsafe { glGetIntegerv(GL_VIEWPORT, vp.as_mut_ptr()) };
        let (vw, vh) = (vp[2].max(1) as f32, vp[3].max(1) as f32);
        let half = self.ff.line_width / 2.0;
        let mut segment = |a: usize, b: usize| {
            let (va, vb) = (vert(a), vert(b));
            let (pa, pb) = (
                ffmath::transform(&mvp, va.pos),
                ffmath::transform(&mvp, vb.pos),
            );
            if pa[3] <= 0.0 || pb[3] <= 0.0 {
                return; // behind the eye: not clipped here
            }
            // Direction in pixels, then the perpendicular offset back in NDC.
            let dx = (pb[0] / pb[3] - pa[0] / pa[3]) * vw / 2.0;
            let dy = (pb[1] / pb[3] - pa[1] / pa[3]) * vh / 2.0;
            let len = (dx * dx + dy * dy).sqrt();
            if len == 0.0 {
                return;
            }
            let (ox, oy) = (-dy / len * half * 2.0 / vw, dx / len * half * 2.0 / vh);
            let base = out.len() as u32;
            for (v, p, s) in [(va, pa, -1.0), (vb, pb, -1.0), (vb, pb, 1.0), (va, pa, 1.0)] {
                out.push(ImmVertex {
                    pos: [p[0] + s * ox * p[3], p[1] + s * oy * p[3], p[2], p[3]],
                    ..v
                });
            }
            idx.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        };
        match prim {
            GL_LINES => (0..n / 2).for_each(|i| segment(2 * i, 2 * i + 1)),
            _ => {
                (1..n).for_each(|i| segment(i - 1, i));
                if prim == GL_LINE_LOOP && n > 2 {
                    segment(n - 1, 0);
                }
            }
        }
    }

    /// Stream `verts` (and `idx`, if any) and draw them through the private vertex array.
    fn draw_imm(&mut self, mode: GLenum, verts: &[ImmVertex], idx: &[u32], pre: bool) {
        if verts.is_empty() || !self.ff.prepare(pre) {
            return;
        }
        let vlen = std::mem::size_of_val(verts);
        let ilen = std::mem::size_of_val(idx);
        // SAFETY: the context is current; the mapping holds vlen + ilen bytes.
        unsafe {
            let Some((off, map)) = self.stream_map(vlen + ilen) else {
                return;
            };
            std::ptr::copy_nonoverlapping(verts.as_ptr().cast::<u8>(), map, vlen);
            std::ptr::copy_nonoverlapping(idx.as_ptr().cast::<u8>(), map.add(vlen), ilen);
            glUnmapBuffer(GL_ARRAY_BUFFER);
            if self.ff.imm_vao == 0 {
                glGenVertexArrays(1, &mut self.ff.imm_vao);
            }
            glBindVertexArray(self.ff.imm_vao);
            if self.ff.imm_vao_ebo != self.stream {
                glBindBuffer(GL_ELEMENT_ARRAY_BUFFER, self.stream);
                for a in [A_VERTEX, A_NORMAL, A_COLOR, A_TEX, A_TEX + 1] {
                    glEnableVertexAttribArray(a);
                }
                self.ff.imm_vao_ebo = self.stream;
            }
            let stride = size_of::<ImmVertex>() as GLsizei;
            let at = |field: usize| (off + field) as *const c_void;
            glVertexAttribPointer(A_VERTEX, 4, 0x1406, 0, stride, at(0));
            glVertexAttribPointer(A_COLOR, 4, 0x1406, 0, stride, at(16));
            glVertexAttribPointer(A_NORMAL, 3, 0x1406, 0, stride, at(32));
            glVertexAttribPointer(A_TEX, 4, 0x1406, 0, stride, at(44));
            glVertexAttribPointer(A_TEX + 1, 4, 0x1406, 0, stride, at(60));
            if idx.is_empty() {
                glDrawArrays(mode, 0, verts.len() as GLsizei);
            } else {
                glDrawElements(mode, idx.len() as GLsizei, GL_UNSIGNED_INT, at(vlen));
            }
            glBindVertexArray(if self.app_vao == 0 {
                self.default_vao
            } else {
                self.app_vao
            });
            glBindBuffer(GL_ARRAY_BUFFER, self.array_buffer);
        }
    }

    /// Vertex `i` of the enabled client arrays (current values for disabled ones), or
    /// None if an enabled array lives in a buffer object.
    fn array_vertex(&self, i: usize) -> Option<ImmVertex> {
        let ff = &self.ff;
        let mut v = ImmVertex {
            pos: [0.0, 0.0, 0.0, 1.0],
            color: ff.color,
            normal: ff.normal,
            tex: [ff.tex[0], ff.tex[1]],
        };
        let on = self.enabled;
        for a in [A_VERTEX, A_NORMAL, A_COLOR, A_TEX, A_TEX + 1] {
            if on & (1 << a) == 0 {
                continue;
            }
            if !self.default_bound() || self.client & (1 << a) == 0 {
                return None;
            }
            // SAFETY: the app's client array covers element i (its contract).
            let x = unsafe { fetch(&self.attribs[a as usize], i) };
            match a {
                A_VERTEX => v.pos = x,
                A_NORMAL => v.normal = [x[0], x[1], x[2]],
                A_COLOR => v.color = x,
                A_TEX => v.tex[0] = x,
                _ => v.tex[1] = x,
            }
        }
        Some(v)
    }

    /// glArrayElement: one vertex from the enabled client arrays (inside glBegin/glEnd).
    pub(super) fn array_element(&mut self, i: GLint) {
        if i < 0 {
            return;
        }
        let Some(v) = self.array_vertex(i as usize) else {
            return;
        };
        let on = self.enabled;
        if on & (1 << A_COLOR) != 0 {
            self.run(Cmd::Color(v.color));
        }
        if on & (1 << A_NORMAL) != 0 {
            self.run(Cmd::Normal(v.normal));
        }
        for u in 0..IMM_UNITS {
            if on & (1 << (A_TEX as usize + u)) != 0 {
                self.run(Cmd::TexCoord(u as u8, v.tex[u]));
            }
        }
        if on & (1 << A_VERTEX) != 0 {
            self.run(Cmd::Vertex(v.pos));
        }
    }

    /// Indices of a glDrawElements call as u32 into `out` (client memory or the bound
    /// element buffer). False: bad type.
    fn read_indices(
        &mut self,
        count: usize,
        ty: GLenum,
        ptr: *const c_void,
        out: &mut Vec<u32>,
    ) -> bool {
        let isz = match ty {
            GL_UNSIGNED_BYTE => 1,
            GL_UNSIGNED_SHORT => 2,
            GL_UNSIGNED_INT => 4,
            _ => return false,
        };
        let bytes = count * isz;
        let mut ebo = self.element_buffer as GLint;
        if !self.default_bound() {
            // SAFETY: a context is current.
            unsafe { glGetIntegerv(GL_ELEMENT_ARRAY_BUFFER_BINDING, &mut ebo) };
        }
        // SAFETY: client index memory holds `bytes` (the app's contract); the buffer
        // read stays within what the app asked GL to read.
        let src: &[u8] = unsafe {
            if ebo != 0 {
                self.scratch.resize(bytes, 0);
                glGetBufferSubData(
                    GL_ELEMENT_ARRAY_BUFFER,
                    ptr as GLintptr,
                    bytes as GLsizeiptr,
                    self.scratch.as_mut_ptr().cast(),
                );
                &self.scratch
            } else if ptr.is_null() {
                return false;
            } else {
                std::slice::from_raw_parts(ptr.cast(), bytes)
            }
        };
        out.clear();
        match isz {
            1 => out.extend(src.iter().map(|&b| b as u32)),
            2 => out.extend(
                src.as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_ne_bytes(*c) as u32),
            ),
            _ => out.extend(
                src.as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| u32::from_ne_bytes(*c)),
            ),
        }
        true
    }

    /// glDrawArrays / glDrawElements with a primitive core lacks, or wide lines from
    /// client arrays. `elements`: (count, type, indices). True: handled here.
    pub(super) fn ff_draw_special(
        &mut self,
        prim: GLenum,
        first: GLint,
        count: GLsizei,
        elements: Option<(GLenum, *const c_void)>,
    ) -> bool {
        let converted = is_converted(prim);
        let wide = self.wide_lines(prim);
        if !(converted || wide) || count <= 0 || first < 0 {
            return false;
        }
        let mut src = std::mem::take(&mut self.ff.idx2);
        let ok = match elements {
            Some((ty, ptr)) => self.read_indices(count as usize, ty, ptr, &mut src),
            None => {
                src.clear();
                src.extend(first as u32..first as u32 + count as u32);
                true
            }
        };
        if ok {
            if wide {
                // Gather the vertices on the CPU when every enabled array is client memory.
                let mut verts = std::mem::take(&mut self.ff.imm);
                verts.clear();
                let all = src.iter().all(|&i| match self.array_vertex(i as usize) {
                    Some(v) => {
                        verts.push(v);
                        true
                    }
                    None => false,
                });
                if all {
                    self.draw_vertices(prim, &verts);
                } else if self.ff.prepare(false) {
                    // Arrays in buffer objects: 1-pixel lines.
                    self.draw_u32(prim, &src);
                }
                verts.clear();
                self.ff.imm = verts;
            } else {
                let mut tri = std::mem::take(&mut self.ff.idx);
                triangulate(prim, src.len(), |i| src[i], &mut tri);
                if self.ff.prepare(false) {
                    self.draw_u32(GL_TRIANGLES, &tri);
                }
                self.ff.idx = tri;
            }
        }
        self.ff.idx2 = src;
        true
    }

    /// Draw `mode` with u32 indices from client memory over the app's arrays.
    fn draw_u32(&mut self, mode: GLenum, idx: &[u32]) {
        if idx.is_empty() {
            return;
        }
        let bytes =
            // SAFETY: plain integers viewed as bytes.
            unsafe { std::slice::from_raw_parts(idx.as_ptr().cast::<u8>(), idx.len() * 4) };
        let count = idx.len() as GLsizei;
        if self.default_bound() {
            let (lo, hi) = index_range(bytes, 4);
            let lo = if self.client_attribs() == 0 || self.mixed() {
                0
            } else {
                lo
            };
            // SAFETY: client arrays cover lo..=hi (the app's contract); the context is
            // current and the copied indices are bound as the element buffer.
            unsafe {
                let Some(off) = self.upload(lo, hi.max(lo), bytes) else {
                    return;
                };
                let ptr = off as *const c_void;
                if lo > 0 {
                    glDrawElementsBaseVertex(mode, count, GL_UNSIGNED_INT, ptr, -(lo as GLint));
                } else {
                    glDrawElements(mode, count, GL_UNSIGNED_INT, ptr);
                }
                glBindBuffer(GL_ELEMENT_ARRAY_BUFFER, self.element_buffer);
            }
        } else {
            // SAFETY: the context is current; the mapping holds the index bytes.
            unsafe {
                let mut prev = 0;
                glGetIntegerv(GL_ELEMENT_ARRAY_BUFFER_BINDING, &mut prev);
                let Some((off, map)) = self.stream_map(bytes.len()) else {
                    return;
                };
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), map, bytes.len());
                glUnmapBuffer(GL_ARRAY_BUFFER);
                glBindBuffer(GL_ARRAY_BUFFER, self.array_buffer);
                glBindBuffer(GL_ELEMENT_ARRAY_BUFFER, self.stream);
                glDrawElements(mode, count, GL_UNSIGNED_INT, off as *const c_void);
                glBindBuffer(GL_ELEMENT_ARRAY_BUFFER, prev as GLuint);
            }
        }
    }

    /// A level-0 image was specified for the GL_TEXTURE_2D bound to the active unit.
    pub(super) fn ff_texture_class(&mut self, class: u8) {
        let ff = &mut self.ff;
        if ff.active >= UNITS {
            return;
        }
        let id = ff.bound2d[ff.active];
        if class == 0 {
            ff.tex_class.remove(&id);
        } else {
            ff.tex_class.insert(id, class);
        }
        for u in 0..UNITS {
            if ff.bound2d[u] == id && ff.unit_class[u] != class {
                ff.unit_class[u] = class;
                ff.key_dirty = true;
            }
        }
    }

    /// Deleted textures: forgotten, and units that had them bound fall back to 0.
    pub(super) fn ff_forget_textures(&mut self, ids: &[GLuint]) {
        let ff = &mut self.ff;
        for id in ids {
            ff.tex_class.remove(id);
        }
        for u in 0..UNITS {
            if ids.contains(&ff.bound2d[u]) {
                ff.bound2d[u] = 0;
                if ff.unit_class[u] != 0 {
                    ff.unit_class[u] = 0;
                    ff.key_dirty = true;
                }
            }
        }
    }

    /// glRect: a quad in the z = 0 plane.
    pub(super) fn rect(&mut self, r: [f32; 4]) {
        self.run(Cmd::Begin(GL_QUADS));
        for (x, y) in [(r[0], r[1]), (r[2], r[1]), (r[2], r[3]), (r[0], r[3])] {
            self.run(Cmd::Vertex([x, y, 0.0, 1.0]));
        }
        self.run(Cmd::End);
    }

    // ---- client-side fixed-function arrays ----

    pub(super) fn client_state(&mut self, array: GLenum, on: bool) {
        let a = match array {
            0x8074 => A_VERTEX,
            0x8075 => A_NORMAL,
            0x8076 => A_COLOR,
            0x8078 => A_TEX + self.ff.client_unit as GLuint,
            0x845E => A_SECONDARY,
            0x8457 => A_FOG,
            _ => return, // index and edge-flag arrays: not emulated
        };
        self.enable_attrib(a, on);
    }

    pub(super) fn client_active_texture(&mut self, unit: GLenum) {
        self.ff.client_unit = (unit.wrapping_sub(GL_TEXTURE0) as usize).min(COORDS - 1);
    }

    pub(super) fn texcoord_attrib(&self) -> GLuint {
        A_TEX + self.ff.client_unit as GLuint
    }

    // ---- display lists ----

    pub(super) fn gen_lists(&mut self, range: GLsizei) -> GLuint {
        if range <= 0 {
            return 0;
        }
        let base = self.ff.next_list;
        self.ff.next_list += range as GLuint;
        for l in base..base + range as GLuint {
            self.ff.lists.insert(l, Vec::new());
        }
        base
    }

    pub(super) fn new_list(&mut self, list: GLuint, mode: GLenum) {
        if list == 0 || self.ff.compiling.is_some() {
            return;
        }
        let mut cmds = self.ff.lists.remove(&list).unwrap_or_default();
        cmds.clear();
        self.ff.compiling = Some(Compiling {
            name: list,
            execute: mode == GL_COMPILE_AND_EXECUTE,
            cmds,
        });
        self.ff.next_list = self.ff.next_list.max(list + 1);
    }

    pub(super) fn end_list(&mut self) {
        if let Some(l) = self.ff.compiling.take() {
            self.ff.lists.insert(l.name, l.cmds);
        }
    }

    pub(super) fn compiling(&self) -> bool {
        self.ff.compiling.is_some()
    }

    fn call_list(&mut self, list: GLuint) {
        if self.ff.call_depth >= 64 {
            return;
        }
        let Some(cmds) = self.ff.lists.remove(&list) else {
            return;
        };
        self.ff.call_depth += 1;
        for &c in &cmds {
            self.run(c);
        }
        self.ff.call_depth -= 1;
        self.ff.lists.entry(list).or_insert(cmds);
    }

    pub(super) fn call_lists(&mut self, n: GLsizei, ty: GLenum, lists: *const c_void) {
        if lists.is_null() {
            return;
        }
        for i in 0..n.max(0) as usize {
            // SAFETY: the app passes n names of type `ty`.
            let l = unsafe {
                match ty {
                    0x1400 => *lists.cast::<i8>().add(i) as i64,
                    0x1401 => *lists.cast::<u8>().add(i) as i64,
                    0x1402 => lists.cast::<i16>().add(i).read_unaligned() as i64,
                    0x1403 => lists.cast::<u16>().add(i).read_unaligned() as i64,
                    0x1404 => lists.cast::<i32>().add(i).read_unaligned() as i64,
                    0x1405 => lists.cast::<u32>().add(i).read_unaligned() as i64,
                    0x1406 => lists.cast::<f32>().add(i).read_unaligned() as i64,
                    _ => return,
                }
            };
            self.run(Cmd::CallList((self.ff.list_base as i64 + l) as GLuint));
        }
    }

    pub(super) fn delete_lists(&mut self, list: GLuint, range: GLsizei) {
        for l in list..list.saturating_add(range.max(0) as GLuint) {
            self.ff.lists.remove(&l);
        }
    }

    pub(super) fn is_list(&self, list: GLuint) -> bool {
        self.ff.lists.contains_key(&list)
    }

    pub(super) fn list_base(&mut self, base: GLuint) {
        self.ff.list_base = base;
    }

    /// glDrawArrays/glDrawElements while compiling a list: client arrays are read now
    /// (GL's rule) and recorded as immediate mode.
    pub(super) fn compile_draw(
        &mut self,
        prim: GLenum,
        first: GLint,
        count: GLsizei,
        elements: Option<(GLenum, *const c_void)>,
    ) {
        let mut src = std::mem::take(&mut self.ff.idx2);
        let ok = match elements {
            Some((ty, ptr)) => self.read_indices(count.max(0) as usize, ty, ptr, &mut src),
            None => {
                src.clear();
                src.extend(first.max(0) as u32..(first.max(0) + count.max(0)) as u32);
                true
            }
        };
        if ok {
            // Record only (execution, for COMPILE_AND_EXECUTE, is the caller's draw).
            let execute = self.ff.compiling.as_ref().is_some_and(|l| l.execute);
            if let Some(l) = self.ff.compiling.as_mut() {
                l.execute = false;
            }
            self.run(Cmd::Begin(prim));
            for &i in &src {
                self.array_element(i as GLint);
            }
            self.run(Cmd::End);
            if let Some(l) = self.ff.compiling.as_mut() {
                l.execute = execute;
            }
        }
        self.ff.idx2 = src;
    }
}
