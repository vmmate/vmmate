//! The fixed-function pixel shader generator: D3D9's texture stage cascade.
//!
//! Inputs: v0 SV_Position (table fog only), v1 COLOR0, v2 COLOR1, v3 + n TEXCOORDn,
//! v11 FOG0 (vertex fog, or z-based table fog from the clip z and w). Textures: stage n samples
//! `t n` with `s n`.
//!
//! Evaluation (D3D9 "Texture Blending"; docs/specs/d3d9-tables.md K.1 where the docs are silent):
//! 1. Textures are sampled in stage order; a stage following BUMPENVMAP(LUMINANCE)
//!    offsets its coordinate by `BUMP_MATRIX * previous texel.xy` and, for LUMINANCE,
//!    scales its texel by `saturate(previous.z * lscale + loffset)`. PROJECTED
//!    coordinates are divided by w (the vertex shader put the divisor there).
//! 2. CURRENT starts as COLOR0; each stage computes its colour (rgb) and alpha (a)
//!    operations from up to three arguments (with COMPLEMENT `1 - x` and ALPHAREPLICATE
//!    `x.aaaa`), saturates, and writes CURRENT or TEMP (RESULTARG). DISABLE ends the
//!    cascade; an alpha DISABLE keeps the alpha; DOTPRODUCT3 writes all four channels.
//!    PREMODULATE gives arg1, and the next stage, when it has a texture, reads CURRENT times
//!    its texel (docs/specs/d3d9-tables.md K-4).
//! 3. SPECULARENABLE adds COLOR1.rgb; then fog (`rgb = f rgb + (1 - f) FOG_COLOR`,
//!    docs/specs/d3d9-tables.md FG-4) and the alpha test (8-bit compare against ALPHA_REF,
//!    discard on failure).

use super::emit::*;
use super::{ARG_UNUSED, FfPsKey, Stage};
use crate::abi::{CB_VMM, Fog, SamplerDim, cmp, ps_vmm};
use crate::ff::d3d::{fog, ta, top};
use vmmate_dxbc::ShaderKind;
use vmmate_dxbc::asm::*;
use vmmate_dxbc::opcodes::reg;

const V_POS: u32 = 0;
const V_DIFFUSE: u32 = 1;
const V_SPECULAR: u32 = 2;
const V_TEX0: u32 = 3;
const V_FOG: u32 = 11;

/// CURRENT.
const R_CUR: u32 = 0;
const R_TEMP: u32 = 1;
/// Arguments 0..2 are loaded into R_ARG + k.
const R_ARG: u32 = 2;
const R_S0: u32 = 5;
const R_S1: u32 = 6;
/// CURRENT premultiplied by the stage's texel, after a PREMODULATE stage (K-4).
const R_PM: u32 = 7;
/// The texel of stage n is in R_TEX + n.
const R_TEX: u32 = 8;
const TEMPS: u32 = 16;

fn vmm(i: u32, swz: &str) -> Opnd {
    cb(CB_VMM, i, swz)
}

fn op(o: u8) -> u32 {
    u32::from(o)
}

fn is_bump(o: u8) -> bool {
    matches!(op(o), top::BUMPENVMAP | top::BUMPENVMAPLUMINANCE)
}

fn sel(a: u8) -> u32 {
    u32::from(a) & ta::SELECTMASK
}

struct Gen<'a> {
    a: Asm,
    key: &'a FfPsKey,
}

impl Gen<'_> {
    fn stage(&self, s: usize) -> &Stage {
        &self.key.stages[s]
    }

    /// The stage's texel (register), or 0 without a texture: an operation that uses a
    /// `D3DTA_TEXTURE` argument there never reaches the generator (docs/specs/d3d9-tables.md K-2:
    /// the key gives such a stage CURRENT).
    fn texel(&self, s: usize, swz: &str) -> Result<Opnd, [f32; 4]> {
        if self.stage(s).tex != SamplerDim::None {
            Ok(rs(R_TEX + s as u32, swz))
        } else {
            Err([0.0; 4])
        }
    }

    /// The texture alpha BLENDTEXTUREALPHA and BLENDTEXTUREALPHAPM read: the stage's texel, or
    /// K-3's value without a texture.
    fn texture_alpha(&self, s: usize) -> Opnd {
        match self_texel_alpha(*self.stage(s)) {
            Some(t) => rs(R_TEX + s as u32, t),
            None => f1(super::untextured_implicit_reads().0),
        }
    }

    fn sample(&mut self, s: usize) {
        let st = *self.stage(s);
        let n = s as u32;
        let mut coord = v(V_TEX0 + n, "xyzw");
        if st.projected {
            self.a
                .ins(
                    "div",
                    &[
                        r(R_S1, "xyzw"),
                        v(V_TEX0 + n, "xyzw"),
                        v(V_TEX0 + n, "wwww"),
                    ],
                )
                .ins("eq", &[r(R_S0, "xyzw"), v(V_TEX0 + n, "xyzw"), f1(0.0)])
                .ins(
                    "movc",
                    &[r(R_S1, "xyzw"), rs(R_S0, "xyzw"), f1(0.0), rs(R_S1, "xyzw")],
                );
            coord = rs(R_S1, "xyzw");
        }
        let prev = (s > 0).then(|| *self.stage(s - 1));
        let bump = prev.filter(|p| is_bump(p.cop));
        if let Some(p) = bump
            && p.tex != SamplerDim::None
        {
            // (du, dv) * matrix: u += m00 du + m10 dv, v += m01 du + m11 dv
            let t = R_TEX + n - 1;
            let m = ps_vmm::BUMP_MATRIX + n - 1;
            self.a
                .ins("dp2", &[r(R_S0, "x"), rs(t, "xyxx"), vmm(m, "xzxx")])
                .ins("dp2", &[r(R_S0, "y"), rs(t, "xyxx"), vmm(m, "ywyy")]);
            if !st.projected {
                self.a.ins("mov", &[r(R_S1, "xyzw"), coord]);
            }
            self.a
                .ins("add", &[r(R_S1, "xy"), rs(R_S1, "xyxx"), rs(R_S0, "xyxx")]);
            coord = rs(R_S1, "xyzw");
        }
        self.a.ins(
            "sample",
            &[r(R_TEX + n, "xyzw"), coord, t(n, "xyzw"), sampler(n)],
        );
        match (self.key.fill >> (2 * n)) & 3 {
            1 => {
                self.a.ins("mov", &[r(R_TEX + n, "z"), f4([1.0; 4])]);
            }
            2 => {
                self.a.ins("mov", &[r(R_TEX + n, "y"), f4([1.0; 4])]);
            }
            3 => {
                self.a.ins("mov", &[r(R_TEX + n, "yz"), f4([1.0; 4])]);
            }
            _ => {}
        }
        if let Some(p) = bump
            && op(p.cop) == top::BUMPENVMAPLUMINANCE
        {
            let l = ps_vmm::BUMP_LUMINANCE + n - 1;
            if p.tex != SamplerDim::None {
                self.a.insc(
                    "mad",
                    SAT,
                    &[
                        r(R_S0, "x"),
                        rs(R_TEX + n - 1, "z"),
                        vmm(l, "x"),
                        vmm(l, "y"),
                    ],
                );
            } else {
                self.a.insc("mov", SAT, &[r(R_S0, "x"), vmm(l, "y")]);
            }
            self.a.ins(
                "mul",
                &[r(R_TEX + n, "xyzw"), rs(R_TEX + n, "xyzw"), rs(R_S0, "x")],
            );
        }
    }

    /// Load argument `arg` of stage `s` into R_ARG + k (all four channels).
    fn load_arg(&mut self, s: usize, k: u32, arg: u8) {
        let a = u32::from(arg);
        let swz = if a & ta::ALPHAREPLICATE != 0 {
            "wwww"
        } else {
            "xyzw"
        };
        let n = s as u32;
        let src: Result<Opnd, [f32; 4]> = match a & ta::SELECTMASK {
            ta::DIFFUSE => Ok(v(V_DIFFUSE, swz)),
            ta::TEXTURE => self.texel(s, swz),
            ta::TFACTOR => Ok(vmm(ps_vmm::TEXTURE_FACTOR, swz)),
            ta::SPECULAR => Ok(v(V_SPECULAR, swz)),
            ta::TEMP => Ok(rs(R_TEMP, swz)),
            ta::CONSTANT => Ok(vmm(ps_vmm::STAGE_CONSTANT + n, swz)),
            _ if self.premodulated(s) => Ok(rs(R_PM, swz)),
            _ => Ok(rs(R_CUR, swz)),
        };
        let dst = r(R_ARG + k, "xyzw");
        let complement = a & ta::COMPLEMENT != 0;
        match src {
            Ok(src) if complement => {
                self.a.ins("add", &[dst, src.negate(), f1(1.0)]);
            }
            Ok(src) => {
                self.a.ins("mov", &[dst, src]);
            }
            Err(c) => {
                let c = if complement { c.map(|x| 1.0 - x) } else { c };
                self.a.ins("mov", &[dst, f4(c)]);
            }
        }
    }

    /// One operation of stage `s` on the channels `mask` ("xyz", "w" or "xyzw").
    fn operation(&mut self, s: usize, mask: &str, o: u8, args: [u8; 3]) {
        let st = *self.stage(s);
        for (k, &arg) in args.iter().enumerate() {
            if arg != ARG_UNUSED {
                self.load_arg(s, k as u32, arg);
            }
        }
        let texture_alpha = self.texture_alpha(s);
        let dst = || r(if st.temp { R_TEMP } else { R_CUR }, mask);
        let a0 = || rs(R_ARG, "xyzw");
        let a1 = || rs(R_ARG + 1, "xyzw");
        let a2 = || rs(R_ARG + 2, "xyzw");
        let s0 = || r(R_S0, "xyzw");
        let s0s = || rs(R_S0, "xyzw");
        let a = &mut self.a;
        // lerp(a2, a1, f) = (a1 - a2) * f + a2
        let blend = |a: &mut Asm, f: Opnd| {
            a.ins("add", &[s0(), a1(), a2().negate()])
                .insc("mad", SAT, &[dst(), s0s(), f, a2()]);
        };
        match op(o) {
            top::SELECTARG1 => {
                a.insc("mov", SAT, &[dst(), a1()]);
            }
            top::SELECTARG2 => {
                a.insc("mov", SAT, &[dst(), a2()]);
            }
            top::MODULATE => {
                a.insc("mul", SAT, &[dst(), a1(), a2()]);
            }
            top::PREMODULATE => {
                a.insc("mov", SAT, &[dst(), a1()]);
            }
            top::MODULATE2X | top::MODULATE4X => {
                let k = if op(o) == top::MODULATE2X { 2.0 } else { 4.0 };
                a.ins("mul", &[s0(), a1(), a2()])
                    .insc("mul", SAT, &[dst(), s0s(), f1(k)]);
            }
            top::ADD => {
                a.insc("add", SAT, &[dst(), a1(), a2()]);
            }
            top::ADDSIGNED => {
                a.ins("add", &[s0(), a1(), a2()])
                    .insc("add", SAT, &[dst(), s0s(), f1(-0.5)]);
            }
            top::ADDSIGNED2X => {
                a.ins("add", &[s0(), a1(), a2()]).insc(
                    "mad",
                    SAT,
                    &[dst(), s0s(), f1(2.0), f1(-1.0)],
                );
            }
            top::SUBTRACT => {
                a.insc("add", SAT, &[dst(), a1(), a2().negate()]);
            }
            top::ADDSMOOTH => {
                // a1 + a2 (1 - a1)
                a.ins("mad", &[s0(), a1().negate(), a2(), a1()]).insc(
                    "add",
                    SAT,
                    &[dst(), s0s(), a2()],
                );
            }
            top::BLENDDIFFUSEALPHA => blend(a, v(V_DIFFUSE, "wwww")),
            top::BLENDTEXTUREALPHA => blend(a, texture_alpha),
            top::BLENDFACTORALPHA => blend(a, vmm(ps_vmm::TEXTURE_FACTOR, "wwww")),
            top::BLENDCURRENTALPHA => blend(a, rs(R_CUR, "wwww")),
            top::BLENDTEXTUREALPHAPM => {
                // a1 + a2 (1 - texture alpha)
                a.ins("add", &[s0(), texture_alpha.negate(), f1(1.0)]).insc(
                    "mad",
                    SAT,
                    &[dst(), a2(), s0s(), a1()],
                );
            }
            top::MODULATEALPHA_ADDCOLOR => {
                a.insc("mad", SAT, &[dst(), a2(), rs(R_ARG + 1, "wwww"), a1()]);
            }
            top::MODULATECOLOR_ADDALPHA => {
                a.insc("mad", SAT, &[dst(), a1(), a2(), rs(R_ARG + 1, "wwww")]);
            }
            top::MODULATEINVALPHA_ADDCOLOR => {
                a.ins("add", &[s0(), rs(R_ARG + 1, "wwww").negate(), f1(1.0)])
                    .insc("mad", SAT, &[dst(), s0s(), a2(), a1()]);
            }
            top::MODULATEINVCOLOR_ADDALPHA => {
                a.ins("add", &[s0(), a1().negate(), f1(1.0)]).insc(
                    "mad",
                    SAT,
                    &[dst(), s0s(), a2(), rs(R_ARG + 1, "wwww")],
                );
            }
            top::DOTPRODUCT3 => {
                // saturate(4 dot(a1.rgb - 0.5, a2.rgb - 0.5)), replicated
                a.ins("add", &[s0(), a1(), f1(-0.5)])
                    .ins("add", &[r(R_S1, "xyzw"), a2(), f1(-0.5)])
                    .ins("dp3", &[r(R_S0, "x"), rs(R_S0, "xyzx"), rs(R_S1, "xyzx")])
                    .insc("mul", SAT, &[dst(), rs(R_S0, "xxxx"), f1(4.0)]);
            }
            top::MULTIPLYADD => {
                a.insc("mad", SAT, &[dst(), a1(), a2(), a0()]);
            }
            top::LERP => {
                // a0 a1 + (1 - a0) a2
                a.ins("add", &[s0(), a1(), a2().negate()]).insc(
                    "mad",
                    SAT,
                    &[dst(), a0(), s0s(), a2()],
                );
            }
            // BUMPENVMAP(LUMINANCE) only affect the next stage's sampling; DISABLE and
            // anything else leave the channels alone.
            _ => {}
        }
    }

    /// D3DTOP_PREMODULATE at stage s - 1 and a texture at stage s: every `D3DTA_CURRENT` of
    /// stage s reads CURRENT times the stage's texel, colour and alpha (docs/specs/d3d9-tables.md
    /// K-4, Microsoft's D3DTEXTUREOP).
    fn premodulated(&self, s: usize) -> bool {
        s > 0
            && self.stage(s).tex != SamplerDim::None
            && [self.stage(s - 1).cop, self.stage(s - 1).aop]
                .iter()
                .any(|&o| op(o) == top::PREMODULATE)
    }

    fn stage_ops(&mut self, s: usize) {
        let st = *self.stage(s);
        if self.premodulated(s) {
            self.a.ins(
                "mul",
                &[
                    r(R_PM, "xyzw"),
                    rs(R_CUR, "xyzw"),
                    rs(R_TEX + s as u32, "xyzw"),
                ],
            );
        }
        let (c, a) = (op(st.cop), op(st.aop));
        // colour and alpha in one go when they compute the same thing
        let same = match (c, a) {
            (top::SELECTARG1, top::SELECTARG1) => st.carg[1] == st.aarg[1],
            (top::SELECTARG1, top::SELECTARG2) => st.carg[1] == st.aarg[2],
            (top::SELECTARG2, top::SELECTARG1) => st.carg[2] == st.aarg[1],
            (top::SELECTARG2, top::SELECTARG2) => st.carg[2] == st.aarg[2],
            _ => c == a && st.carg == st.aarg,
        };
        if same && !is_bump(st.cop) {
            self.operation(s, "xyzw", st.cop, st.carg);
            return;
        }
        if !is_bump(st.cop) {
            self.operation(s, "xyz", st.cop, st.carg);
        }
        if a != top::DISABLE && !is_bump(st.aop) {
            self.operation(s, "w", st.aop, st.aarg);
        }
    }

    fn alpha_test(&mut self) {
        let f = self.key.alpha_test;
        if f == 0 || f == cmp::ALWAYS {
            return;
        }
        if f == cmp::NEVER {
            self.a.full("discard", NZ, &[], &[Opnd::imm([!0; 4])], &[]);
            return;
        }
        // D3D9 compares 8-bit values: alpha and reference rounded to 0..255
        self.a
            .insc("mov", SAT, &[r(R_S0, "x"), rs(R_CUR, "w")])
            .ins("mul", &[r(R_S0, "x"), rs(R_S0, "x"), f1(255.0)])
            .ins("round_ne", &[r(R_S0, "x"), rs(R_S0, "x")])
            .ins(
                "mul",
                &[r(R_S0, "y"), vmm(ps_vmm::ALPHA_REF, "x"), f1(255.0)],
            )
            .ins("round_ne", &[r(R_S0, "y"), rs(R_S0, "y")]);
        let (alpha, aref) = (rs(R_S0, "x"), rs(R_S0, "y"));
        // the discard condition is the negated test
        let (name, x, y) = match f {
            cmp::LESS => ("ge", alpha, aref),
            cmp::EQUAL => ("ne", alpha, aref),
            cmp::LESSEQUAL => ("lt", aref, alpha),
            cmp::GREATER => ("ge", aref, alpha),
            cmp::NOTEQUAL => ("eq", alpha, aref),
            _ => ("lt", alpha, aref), // GREATEREQUAL
        };
        self.a.ins(name, &[r(R_S0, "z"), x, y]).full(
            "discard",
            NZ,
            &[],
            &[Opnd::sel1(reg::TEMP, &[R_S0], "z")],
            &[],
        );
    }

    /// Fog (docs/specs/d3d9-tables.md section M): the factor f is the interpolated vertex
    /// factor (FG-6) or table fog of the pixel's depth (FG-7), and red, green and blue become
    /// `f C + (1 - f) FOG_COLOR` (FG-4); alpha is not fogged.
    fn fog(&mut self) {
        let mode = match self.key.fog {
            Fog::None => return,
            Fog::Vertex => fog::NONE,
            Fog::Exp => fog::EXP,
            Fog::Exp2 => fog::EXP2,
            Fog::Linear => fog::LINEAR,
        };
        if mode == fog::NONE {
            self.a.insc("mov", SAT, &[r(R_S1, "x"), v(V_FOG, "x")]);
        } else {
            // FG-7a: w-fog; FG-7b and FG-7c: the device z, from the clip z and w in FOG0
            // (fog_z) or the pixel's own
            if self.key.fog_w {
                self.a.ins("mov", &[r(R_S1, "w"), v(V_POS, "w")]);
            } else if self.key.fog_z {
                self.a
                    .ins("div", &[r(R_S1, "w"), v(V_FOG, "y"), v(V_FOG, "z")]);
            } else {
                self.a.ins("mov", &[r(R_S1, "w"), v(V_POS, "z")]);
            }
            fog_factor(
                &mut self.a,
                mode,
                true,
                rs(R_S1, "w"),
                &|s| vmm(ps_vmm::FOG_PARAMS, s),
                R_S1,
            );
        }
        self.a
            .ins(
                "add",
                &[
                    r(R_S0, "xyz"),
                    rs(R_CUR, "xyzx"),
                    vmm(ps_vmm::FOG_COLOR, "xyzx").negate(),
                ],
            )
            .ins(
                "mad",
                &[
                    r(R_CUR, "xyz"),
                    rs(R_S0, "xyzx"),
                    rs(R_S1, "xxxx"),
                    vmm(ps_vmm::FOG_COLOR, "xyzx"),
                ],
            );
    }
}

/// The swizzle reading the stage's own texel alpha, if it has a texture.
fn self_texel_alpha(st: Stage) -> Option<&'static str> {
    (st.tex != SamplerDim::None).then_some("wwww")
}

pub(super) fn generate(key: &FfPsKey) -> Vec<u8> {
    let n = key.count as usize;
    let stages = &key.stages[..n];
    let args = || {
        stages
            .iter()
            .flat_map(|s| s.carg.iter().chain(&s.aarg))
            .filter(|&&a| a != ARG_UNUSED)
    };
    let specular = key.specular || args().any(|&a| sel(a) == ta::SPECULAR);
    let temp = stages.iter().any(|s| s.temp) || args().any(|&a| sel(a) == ta::TEMP);
    let table_fog = matches!(key.fog, Fog::Linear | Fog::Exp | Fog::Exp2);
    let color_mode = if key.flat { 1 } else { 2 };

    let mut ins = Vec::new();
    let mut g = Gen {
        a: Asm::new(ShaderKind::Pixel, 5, 0),
        key,
    };
    dcl_cb(&mut g.a, CB_VMM, ps_vmm::SIZE);
    for (s, st) in stages.iter().enumerate() {
        if st.tex != SamplerDim::None {
            dcl_texture(&mut g.a, s as u32, st.tex);
        }
    }
    if table_fog {
        ins.push(Sig::f("SV_Position", 0, sv::POSITION, V_POS, 0xf));
        dcl_input_ps_position(&mut g.a, V_POS);
    }
    ins.push(Sig::f("COLOR", 0, 0, V_DIFFUSE, 0xf));
    dcl_input_ps(&mut g.a, color_mode, V_DIFFUSE);
    if specular {
        ins.push(Sig::f("COLOR", 1, 0, V_SPECULAR, 0xf));
        dcl_input_ps(&mut g.a, color_mode, V_SPECULAR);
    }
    for (s, st) in stages.iter().enumerate() {
        if st.tex != SamplerDim::None {
            let name = if key.point_sprite {
                crate::abi::POINTCOORD
            } else {
                "TEXCOORD"
            };
            ins.push(Sig::f(name, s as u32, 0, V_TEX0 + s as u32, 0xf));
            dcl_input_ps(&mut g.a, 2, V_TEX0 + s as u32);
        }
    }
    if key.fog == Fog::Vertex || key.fog_z {
        ins.push(Sig::f("FOG", 0, 0, V_FOG, 0xf));
        dcl_input_ps(&mut g.a, 2, V_FOG);
    }
    dcl_output(&mut g.a, 0);
    dcl_temps(&mut g.a, TEMPS);

    g.a.ins("mov", &[r(R_CUR, "xyzw"), v(V_DIFFUSE, "xyzw")]);
    if temp {
        g.a.ins("mov", &[r(R_TEMP, "xyzw"), f1(0.0)]);
    }
    for (s, st) in stages.iter().enumerate() {
        if st.tex != SamplerDim::None {
            g.sample(s);
        }
    }
    for s in 0..n {
        g.stage_ops(s);
    }
    if key.specular {
        g.a.insc(
            "add",
            SAT,
            &[r(R_CUR, "xyz"), rs(R_CUR, "xyzx"), v(V_SPECULAR, "xyzx")],
        );
    }
    g.fog();
    g.alpha_test();
    g.a.ins("mov", &[o(0, "xyzw"), rs(R_CUR, "xyzw")])
        .ins("ret", &[]);
    shader(&ins, &[Sig::f("SV_Target", 0, 0, 0, 0xf)], &g.a)
}
