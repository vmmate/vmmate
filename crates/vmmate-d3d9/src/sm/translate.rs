//! [`Program`] -> DXBC SM5, following the contract in [`crate::abi`].
//!
//! ## Registers
//! - `r#` -> DXBC `r#` (0..32); VMMate's own temps (a0, aL/loop counters, p0, the
//!   position and oC0 accumulators, ps_1_x `t#`, scratch) are allocated above them.
//!   Scratch temps live for one D3D9 instruction.
//! - `c#` -> `cb0[#]`, or an immediate for a `def`ined register (relative reads always
//!   go to cb0; the device copies the defs there, see [`ShaderInfo::defs`]). ps_1_x reads
//!   are clamped to [-1, 1] like D3D9 hardware. `i#` -> `cb1[#]` (int4), `b#` ->
//!   `cb1[16 + #].x`, VMMate internals in `cb2`.
//! - `a0` holds integers (`mova` rounds to nearest; vs_1_1 `mov a0` floors); `aL` and
//!   the remaining iteration count of each loop nesting level share one temp (`.x`, `.y`).
//! - `p0` is a temp of all-ones / zero masks; a predicated instruction computes its value
//!   into scratch and merges it with `movc`.
//!
//! ## Linkage
//! Vertex outputs: `o0` = SV_Position (from an accumulator, plus the half-pixel fixup);
//! vs_1/2: `o1..o11` = [`LEGACY_OUTPUTS`]; vs_3: D3D9 `o#` -> DXBC `o(1 + #)` (so `o[aL]`
//! indexes directly), extra outputs from `o13`.
//! Pixel inputs: `v0` = SV_Position, `v1` = SV_IsFrontFace; ps_1/2: `v2/v3` = COLOR0/1,
//! `v4..v11` = TEXCOORD0..7, `v12` = FOG0 (vertex fog); ps_3: D3D9 `v#` -> `v(2 + #)`.
//!
//! ## Control flow
//! if/else/endif, rep and loop (DXBC `loop` with a counted `breakc`, at most 255
//! iterations like D3D9), break/breakc/breakp map onto DXBC flow; subroutines
//! (`call`/`callnz`) are inlined at the call site.

use super::Error;
use super::emit::*;
use super::parse::{Dst, Ins, Program, Reg, Rel, Src};
use super::token::{self, cmp, op, rt, sm as smod, tex};
use crate::abi::{
    self, CB_FLOAT, CB_INTBOOL, CB_VMM, Fog, INTBOOL_REGISTERS, LEGACY_OUTPUTS, PS_FLOAT_CONSTANTS,
    PackedInputs, PsVariant, SamplerDim, Semantic, ShaderInfo, VS_FLOAT_CONSTANTS, VsVariant,
    ps_vmm, usage, vs_vmm,
};
use crate::ff::d3d::fog;
use std::collections::BTreeMap;
use vmmate_dxbc::ShaderKind;
use vmmate_dxbc::asm::{Asm, Idx, Opnd, Sig, sv};
use vmmate_dxbc::opcodes::reg;

pub(super) type R<T> = Result<T, Error>;

pub(super) fn malformed<T>(m: impl Into<String>) -> R<T> {
    Err(Error::Malformed(m.into()))
}

pub(super) fn unsupported<T>(m: impl Into<String>) -> R<T> {
    Err(Error::Unsupported(m.into()))
}

/// D3D9 temps (`r0..r31`) occupy DXBC r0..r31.
const D3D_TEMPS: u32 = 32;
/// Bound on the emitted program (subroutine inlining can multiply it).
const MAX_EMITTED: usize = 1 << 18;
/// Subroutine nesting (D3D9 allows 4).
const MAX_CALL_DEPTH: usize = 8;

/// Pixel input registers.
pub(super) const PS_POS: u32 = 0;
pub(super) const PS_FACE: u32 = 1;
const PS_COLOR: u32 = 2;
pub(super) const PS_TEXCOORD: u32 = 4;
const PS_FOG: u32 = 12;
/// ps_3_0 `v#` base.
const PS3_INPUT: u32 = 2;
/// vs_3_0 extra outputs start here.
const VS3_EXTRA: u32 = 13;
const MAX_IO: u32 = 32;

pub(super) enum Variant<'a> {
    Vs(&'a VsVariant, PackedInputs),
    Ps(&'a PsVariant),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Flow {
    If,
    Else,
    Rep,
    Loop,
}

/// One rep/loop nesting level.
struct Frame {
    /// `.x` aL, `.y` remaining iterations.
    temp: u32,
    /// loop: the i# register (step in `.z`).
    step: Option<S>,
}

pub(super) struct Tr<'a> {
    pub p: &'a Program,
    pub vs: bool,
    pub major: u8,
    pub minor: u8,
    pub psv: PsVariant,
    extra: Vec<Semantic>,
    /// User clip planes written (vs only).
    clip: u8,
    /// Vertex inputs fed by integer elements (bit = v#): unsigned, signed (VsVariant).
    int_in: (u16, u16),
    /// Vertex inputs fed by packed 10:10:10 elements (UDEC3, DEC3N).
    packed: PackedInputs,
    /// Their float values: v# -> temp, converted at entry.
    vs_conv: BTreeMap<u32, u32>,
    /// The point size temp (vs_1/2, and vs_3 without a PSIZE output): starts at D3DRS_POINTSIZE,
    /// oPts writes go to it, clamped to POINTSIZE_MIN/MAX at the end (D3D9) (Windows;
    /// d3d9-tables.md section R).
    psize_t: Option<u32>,
    /// vs_1/2: the temps oD1 and oFog write, which the epilogue writes out
    /// (docs/specs/d3d9-tables.md FG-6d, FG-6e, FG-9).
    legacy_t: Option<(u32, u32)>,
    /// vs_1/2: an instruction writes oFog.
    wrote_fog: bool,
    pub em: Em,
    persist: u32,
    scratch: u32,
    high: u32,
    a0: u32,
    pub p0: u32,
    pos: u32,
    pub oc0: u32,
    /// ps_1_0..1_3 `t#` registers.
    pub tex_t: [u32; 8],
    /// ps_1_x texm3x2/3x3 accumulator and the texcoord registers of its rows.
    pub tm: u32,
    pub tm_rows: Vec<u32>,
    loop_temps: Vec<u32>,
    frames: Vec<Frame>,
    flow: Vec<Flow>,
    calls: Vec<u32>,
    fdefs: BTreeMap<u32, [u32; 4]>,
    idefs: BTreeMap<u32, [u32; 4]>,
    bdefs: BTreeMap<u32, u32>,
    rel_c: bool,
    max_c: u32,
    pub int_bool: bool,
    pub cb2: bool,
    /// Declared sampler dimensions (dcl).
    dcl_dims: [SamplerDim; 16],
    pub samplers: [SamplerDim; 16],
    vs_in: Vec<(Semantic, u32)>,
    /// vs_3_0 output dcls (semantic, register, mask) and the position register.
    vs3_out: Vec<(Semantic, u32, u8)>,
    vs3_pos: Option<u32>,
    /// ps_3_0 input dcls (semantic, register, mask, centroid).
    ps3_in: Vec<(Semantic, u32, u8, bool)>,
    /// ps_3_0 registers declared more than once (packed): merged into a temp.
    ps3_merged: BTreeMap<u32, u32>,
    /// ps_2_x dcl centroid flags of v0/v1 (bits 0-1) and t0-7 (bits 2-9).
    ps2_centroid: u32,
    /// Pixel input registers read (bit = DXBC register).
    pub ps_used: u32,
    pub targets: u8,
    pub depth: bool,
    labels: BTreeMap<u32, (usize, usize)>,
    main_end: usize,
}

fn lane_str(c: u8) -> &'static str {
    ["x", "y", "z", "w"][usize::from(c & 3)]
}

fn dim_of(t: u8) -> SamplerDim {
    match t {
        tex::CUBE => SamplerDim::Cube,
        tex::VOLUME => SamplerDim::Volume,
        _ => SamplerDim::Tex2D,
    }
}

impl<'a> Tr<'a> {
    fn new(p: &'a Program, var: Variant<'_>) -> Tr<'a> {
        let (psv, extra, clip, int_in, packed) = match var {
            Variant::Vs(v, packed) => (
                PsVariant::default(),
                v.extra_outputs.clone(),
                v.clip_planes.min(6),
                (v.uint_inputs, v.sint_inputs),
                packed,
            ),
            Variant::Ps(v) => (*v, Vec::new(), 0, (0, 0), PackedInputs::default()),
        };
        Tr {
            p,
            vs: p.vertex,
            major: p.major,
            minor: p.minor,
            psv,
            extra,
            clip,
            int_in,
            packed,
            vs_conv: BTreeMap::new(),
            psize_t: None,
            legacy_t: None,
            wrote_fog: false,
            em: Em::new(if p.vertex {
                ShaderKind::Vertex
            } else {
                ShaderKind::Pixel
            }),
            persist: D3D_TEMPS,
            scratch: 0,
            high: D3D_TEMPS,
            a0: 0,
            p0: 0,
            pos: 0,
            oc0: 0,
            tex_t: [0; 8],
            tm: 0,
            tm_rows: Vec::new(),
            loop_temps: Vec::new(),
            frames: Vec::new(),
            flow: Vec::new(),
            calls: Vec::new(),
            fdefs: BTreeMap::new(),
            idefs: BTreeMap::new(),
            bdefs: BTreeMap::new(),
            rel_c: false,
            max_c: 0,
            int_bool: false,
            cb2: false,
            dcl_dims: [SamplerDim::None; 16],
            samplers: [SamplerDim::None; 16],
            vs_in: Vec::new(),
            vs3_out: Vec::new(),
            vs3_pos: None,
            ps3_in: Vec::new(),
            ps3_merged: BTreeMap::new(),
            ps2_centroid: 0,
            ps_used: 0,
            targets: 0,
            depth: false,
            labels: BTreeMap::new(),
            main_end: p.ins.len(),
        }
    }

    pub fn ps1x(&self) -> bool {
        !self.vs && self.major == 1
    }

    /// ps_1_0..ps_1_3 (texture registers are temps).
    pub fn ps13(&self) -> bool {
        self.ps1x() && self.minor < 4
    }

    /// A persistent temp (no scratch may be live).
    fn alloc(&mut self) -> u32 {
        let t = self.persist;
        self.persist += 1;
        self.high = self.high.max(self.persist + self.scratch);
        t
    }

    /// A scratch temp, live until the end of the current D3D9 instruction.
    pub fn tmp(&mut self) -> u32 {
        let t = self.persist + self.scratch;
        self.scratch += 1;
        self.high = self.high.max(t + 1);
        t
    }

    /// `name t, srcs` into a fresh scratch temp (all lanes).
    pub fn calc(&mut self, name: &str, s: &[&S]) -> S {
        let t = self.tmp();
        self.em.op(name, &D::temp(t, 0xf), s);
        S::temp(t)
    }

    pub fn calc_sat(&mut self, name: &str, s: &[&S]) -> S {
        let t = self.tmp();
        self.em.op_sat(name, true, &D::temp(t, 0xf), s);
        S::temp(t)
    }

    pub fn vmm(&mut self, r: u32) -> S {
        self.cb2 = true;
        S::cb(CB_VMM, r)
    }

    // ---------------------------------------------------------------- scan

    fn scan(&mut self) -> R<()> {
        let p = self.p;
        let mut main_end = None;
        for (k, i) in p.ins.iter().enumerate() {
            let check_rel = |r: &Reg, rel: &Option<Rel>| r.ty == rt::CONST && rel.is_some();
            if i.src.iter().any(|s| check_rel(&s.reg, &s.rel)) {
                self.rel_c = true;
            }
            match i.op {
                op::DEF => {
                    let d = dst_of(i)?;
                    self.fdefs.insert(d.reg.num, i.imm);
                }
                op::DEFI => {
                    let d = dst_of(i)?;
                    self.idefs.insert(d.reg.num, i.imm);
                }
                op::DEFB => {
                    let d = dst_of(i)?;
                    self.bdefs.insert(d.reg.num, i.imm[0]);
                }
                op::DCL => self.scan_dcl(i)?,
                op::LABEL | op::RET if main_end.is_none() => main_end = Some(k),
                _ => {}
            }
            if i.op == op::LABEL {
                let l = i
                    .src
                    .first()
                    .filter(|s| s.reg.ty == rt::LABEL)
                    .ok_or_else(|| Error::Malformed("label without a label register".into()))?
                    .reg
                    .num;
                let end = p.ins[k + 1..]
                    .iter()
                    .position(|x| x.op == op::RET || x.op == op::LABEL)
                    .map_or(p.ins.len(), |e| k + 1 + e);
                self.labels.insert(l, (k + 1, end));
            }
        }
        self.main_end = main_end.unwrap_or(p.ins.len());
        // ps_3_0 packed input registers
        if !self.vs && self.major == 3 {
            let mut count: BTreeMap<u32, u32> = BTreeMap::new();
            for (_, r, _, _) in &self.ps3_in {
                *count.entry(*r).or_default() += 1;
            }
            for (r, n) in count {
                if n > 1 {
                    let t = self.alloc();
                    self.ps3_merged.insert(r, t);
                }
            }
        }
        Ok(())
    }

    fn scan_dcl(&mut self, i: &Ins) -> R<()> {
        let (Some(d), Some(dcl)) = (i.dst, i.dcl) else {
            return malformed("dcl without operands");
        };
        let sem = Semantic::new(dcl.usage, dcl.index);
        let n = d.reg.num;
        match d.reg.ty {
            rt::SAMPLER => {
                if n >= 16 || (self.vs && n >= 4) {
                    return malformed(format!("sampler s{n}"));
                }
                self.dcl_dims[n as usize] = dim_of(dcl.tex);
            }
            rt::INPUT if self.vs => {
                if n >= 16 {
                    return malformed(format!("input v{n}"));
                }
                if !self.vs_in.iter().any(|x| x.1 == n) {
                    self.vs_in.push((sem, n));
                }
            }
            rt::OUTPUT if self.vs && self.major == 3 => {
                if n >= 12 {
                    return malformed(format!("output o{n}"));
                }
                if sem == Semantic::new(usage::POSITION, 0) {
                    self.vs3_pos = Some(n);
                } else {
                    self.vs3_out.push((sem, n, d.mask));
                }
            }
            rt::INPUT if self.major == 3 => {
                if n >= 10 {
                    return malformed(format!("input v{n}"));
                }
                self.ps3_in.push((sem, n, d.mask, d.centroid));
            }
            rt::INPUT if n < 2 && d.centroid => self.ps2_centroid |= 1 << n,
            rt::TEXTURE if !self.vs && n < 8 && d.centroid => self.ps2_centroid |= 4 << n,
            _ => {}
        }
        Ok(())
    }

    // ------------------------------------------------------------- sources

    /// The temp of the innermost `loop` (aL).
    fn al_temp(&self) -> R<u32> {
        self.frames
            .iter()
            .rev()
            .find(|f| f.step.is_some())
            .map(|f| f.temp)
            .ok_or_else(|| Error::Malformed("aL outside a loop".into()))
    }

    fn rel_idx(&mut self, r: Rel, off: u32) -> R<Idx> {
        let t = match r.reg.ty {
            rt::ADDR if self.vs => self.a0,
            rt::LOOP => self.al_temp()?,
            _ => return malformed("bad relative address register"),
        };
        let lane = if r.reg.ty == rt::LOOP { 0 } else { r.comp };
        Ok(Idx::Rel(off, Opnd::sel1(reg::TEMP, &[t], lane_str(lane))))
    }

    fn fold(v: [f32; 4], f: impl Fn(f32) -> f32) -> S {
        S::f4(v.map(f))
    }

    /// Apply a D3D9 source modifier to a (swizzled) value.
    pub fn modify(&mut self, v: S, m: u8) -> R<S> {
        if let Some(f) = v.imm_f() {
            let s = |f: [f32; 4], g: fn(f32) -> f32| Self::fold(f, g);
            return Ok(match m {
                smod::NONE | smod::DZ | smod::DW | smod::NOT => v,
                smod::NEG => s(f, |x| -x),
                smod::BIAS => s(f, |x| x - 0.5),
                smod::BIASNEG => s(f, |x| 0.5 - x),
                smod::SIGN => s(f, |x| 2.0 * x - 1.0),
                smod::SIGNNEG => s(f, |x| 1.0 - 2.0 * x),
                smod::COMP => s(f, |x| 1.0 - x),
                smod::X2 => s(f, |x| 2.0 * x),
                smod::X2NEG => s(f, |x| -2.0 * x),
                smod::ABS => s(f, f32::abs),
                smod::ABSNEG => s(f, |x| -x.abs()),
                _ => return malformed(format!("source modifier {m}")),
            });
        }
        Ok(match m {
            smod::NONE | smod::DZ | smod::DW | smod::NOT => v,
            smod::NEG => v.neg(),
            smod::ABS => v.abs(),
            smod::ABSNEG => v.abs().neg(),
            smod::BIAS => self.calc("add", &[&v, &S::f(-0.5)]),
            smod::BIASNEG => self.calc("add", &[&v.neg(), &S::f(0.5)]),
            smod::SIGN => self.calc("mad", &[&v, &S::f(2.0), &S::f(-1.0)]),
            smod::SIGNNEG => self.calc("mad", &[&v, &S::f(-2.0), &S::f(1.0)]),
            smod::COMP => self.calc("add", &[&v.neg(), &S::f(1.0)]),
            smod::X2 => self.calc("add", &[&v, &v]),
            smod::X2NEG => self.calc("mul", &[&v, &S::f(-2.0)]),
            _ => return malformed(format!("source modifier {m}")),
        })
    }

    /// A source operand with swizzle and modifier applied.
    pub fn src(&mut self, s: &Src) -> R<S> {
        let base = self.src_reg(s.reg, s.rel)?;
        let v = base.swz(s.swz);
        self.modify(v, s.modi)
    }

    /// The `n`th source of an instruction.
    pub fn arg(&mut self, i: &Ins, n: usize) -> R<S> {
        let s = *src_of(i, n)?;
        self.src(&s)
    }

    /// A texture coordinate input (TEXCOORDn).
    pub fn texcoord(&mut self, n: u32) -> R<S> {
        if n >= 8 {
            return malformed(format!("texture coordinate t{n}"));
        }
        self.ps_used |= 1 << (PS_TEXCOORD + n);
        Ok(S::input(PS_TEXCOORD + n))
    }

    fn const_src(&mut self, n: u32, rel: Option<Rel>) -> R<S> {
        let limit = if self.vs {
            VS_FLOAT_CONSTANTS
        } else {
            PS_FLOAT_CONSTANTS
        };
        let v = if let Some(r) = rel {
            if n >= limit {
                return malformed(format!("c[{n} + rel]"));
            }
            self.rel_c = true;
            let i = self.rel_idx(r, n)?;
            S::reg(reg::CONSTANT_BUFFER, vec![Idx::Imm(CB_FLOAT), i])
        } else if n >= limit {
            return malformed(format!("constant c{n}"));
        } else if let Some(d) = self.fdefs.get(&n) {
            S::u4(*d)
        } else {
            self.max_c = self.max_c.max(n + 1);
            S::cb(CB_FLOAT, n)
        };
        if self.ps1x() {
            // ps_1_x constants are clamped to [-1, 1]
            if let Some(f) = v.imm_f() {
                return Ok(Self::fold(f, |x| x.clamp(-1.0, 1.0)));
            }
            let t = self.calc("max", &[&v, &S::f(-1.0)]);
            return Ok(self.calc("min", &[&t, &S::f(1.0)]));
        }
        Ok(v)
    }

    fn src_reg(&mut self, r: Reg, rel: Option<Rel>) -> R<S> {
        let n = r.num;
        Ok(match r.ty {
            rt::TEMP => {
                if n >= D3D_TEMPS {
                    return malformed(format!("temp r{n}"));
                }
                S::temp(n)
            }
            rt::INPUT if self.vs => {
                if n >= 16 {
                    return malformed(format!("input v{n}"));
                }
                if let Some(r) = rel {
                    // relative input reads see the raw registers: a converted (integer-fed) input
                    // would read its integer bits
                    if !self.vs_conv.is_empty() {
                        return unsupported(
                            "relative addressing of inputs fed by integer elements",
                        );
                    }
                    let i = self.rel_idx(r, n)?;
                    S::reg(reg::INPUT, vec![i])
                } else if let Some(t) = self.vs_conv.get(&n) {
                    S::temp(*t)
                } else if self.vs_in.iter().any(|x| x.1 == n) {
                    S::input(n)
                } else {
                    S::f(0.0)
                }
            }
            rt::INPUT if self.major == 3 => {
                if n >= 10 {
                    return malformed(format!("input v{n}"));
                }
                if let Some(r) = rel {
                    for (_, k, _, _) in &self.ps3_in {
                        self.ps_used |= 1 << (PS3_INPUT + k);
                    }
                    let i = self.rel_idx(r, n + PS3_INPUT)?;
                    S::reg(reg::INPUT, vec![i])
                } else if let Some(t) = self.ps3_merged.get(&n) {
                    S::temp(*t)
                } else if self.ps3_in.iter().any(|x| x.1 == n) {
                    self.ps_used |= 1 << (PS3_INPUT + n);
                    S::input(PS3_INPUT + n)
                } else {
                    S::f(0.0)
                }
            }
            rt::INPUT => {
                if n >= 2 {
                    return malformed(format!("color input v{n}"));
                }
                self.ps_used |= 1 << (PS_COLOR + n);
                S::input(PS_COLOR + n)
            }
            rt::CONST => self.const_src(n, rel)?,
            rt::TEXTURE if !self.vs => {
                if n >= 8 {
                    return malformed(format!("texture register t{n}"));
                }
                if self.major >= 3 {
                    return malformed("t# in a ps_3_0 shader");
                }
                if self.ps13() {
                    S::temp(self.tex_t[n as usize])
                } else {
                    self.texcoord(n)?
                }
            }
            rt::MISCTYPE if !self.vs && self.major == 3 => match n {
                0 => {
                    self.ps_used |= 1 << PS_POS;
                    // D3D9 pixel centres are integers
                    self.calc("add", &[&S::input(PS_POS), &S::f4([-0.5, -0.5, 0.0, 0.0])])
                }
                1 => {
                    self.ps_used |= 1 << PS_FACE;
                    self.calc(
                        "movc",
                        &[&S::input(PS_FACE).lane(0), &S::f(1.0), &S::f(-1.0)],
                    )
                }
                _ => return malformed(format!("misc register {n}")),
            },
            t => return malformed(format!("register type {t} as an arithmetic source")),
        })
    }

    /// An integer constant `i#` (int4).
    fn int_src(&mut self, s: &Src) -> R<S> {
        if s.reg.ty != rt::CONSTINT || s.reg.num >= abi::INT_CONSTANTS {
            return malformed("expected an i# register");
        }
        Ok(match self.idefs.get(&s.reg.num) {
            Some(v) => S::u4(*v),
            None => {
                self.int_bool = true;
                S::cb(CB_INTBOOL, s.reg.num)
            }
        })
    }

    /// A boolean condition (`b#` or a `p0` lane): (value in .x, test nonzero).
    fn bool_src(&mut self, s: &Src) -> R<(S, bool)> {
        let nz = s.modi != smod::NOT;
        match s.reg.ty {
            rt::CONSTBOOL if s.reg.num < abi::BOOL_CONSTANTS => {
                let v = match self.bdefs.get(&s.reg.num) {
                    Some(&b) => S::u(u32::from(b != 0)),
                    None => {
                        self.int_bool = true;
                        S::cb(CB_INTBOOL, abi::BOOL_BASE + s.reg.num).lane(0)
                    }
                };
                Ok((v, nz))
            }
            rt::PREDICATE => Ok((S::temp(self.p0).swz(s.swz).lane(0), nz)),
            _ => malformed("expected a b# or p0 condition"),
        }
    }

    // -------------------------------------------------------- destinations

    /// Where a D3D9 destination goes: DXBC register (with the D3D9 mask) and whether
    /// the value is saturated on write; None = discarded (oPts).
    pub fn target(&mut self, d: &Dst) -> R<Option<(D, bool)>> {
        let n = d.reg.num;
        let m = d.mask;
        if d.rel.is_some() && !(self.vs && self.major == 3 && d.reg.ty == rt::OUTPUT) {
            return unsupported("relative addressing of a destination other than vs_3_0 o#");
        }
        Ok(Some(match d.reg.ty {
            rt::TEMP if n < D3D_TEMPS => (D::temp(n, m), false),
            rt::TEXTURE if self.ps13() && n < 8 => (D::temp(self.tex_t[n as usize], m), false),
            rt::PREDICATE if n == 0 => (D::temp(self.p0, m), false),
            rt::RASTOUT if self.vs && self.major < 3 => match n {
                0 => (D::temp(self.pos, m), false),
                1 => {
                    self.wrote_fog = true;
                    let m = if m == 0 { 1 } else { m };
                    match self.legacy_t {
                        Some((_, f)) => (D::temp(f, m), false),
                        None => (D::out(1 + 10, m), false),
                    }
                }
                2 => match self.psize_t {
                    Some(t) => (D::temp(t, 1), false),
                    None => (D::out(abi::PSIZE_OUTPUT, 1), false),
                },
                _ => return malformed(format!("rasterizer output {n}")),
            },
            rt::ATTROUT if self.vs && self.major < 3 && n < 2 => match self.legacy_t {
                Some((d1, _)) if n == 1 => (D::temp(d1, m), true),
                _ => (D::out(1 + n, m), true),
            },
            rt::OUTPUT if self.vs && self.major < 3 && n < 8 => (D::out(3 + n, m), false),
            rt::OUTPUT if self.vs && n < 12 => {
                if let Some(r) = d.rel {
                    let i = self.rel_idx(r, n + 1)?;
                    (
                        D {
                            ty: reg::OUTPUT,
                            idx: vec![i],
                            mask: m,
                        },
                        false,
                    )
                } else if Some(n) == self.vs3_pos {
                    (D::temp(self.pos, m), false)
                } else {
                    // FG-6d: the output declared dcl_fog is clamped to 0 to 1 per vertex
                    let fog = self
                        .vs3_out
                        .iter()
                        .any(|(s, r, fm)| s.usage == usage::FOG && *r == n && m & !fm == 0);
                    (D::out(1 + n, m), fog)
                }
            }
            rt::COLOROUT if !self.vs && n < 4 => {
                self.targets |= 1 << n;
                if n == 0 {
                    (D::temp(self.oc0, m), false)
                } else {
                    (D::out(n, m), false)
                }
            }
            rt::DEPTHOUT if !self.vs => {
                self.depth = true;
                (D::depth(), true)
            }
            t => return malformed(format!("register type {t} #{n} as a destination")),
        }))
    }

    /// Write `v` (lanes aligned with the destination) to the instruction's destination
    /// with its shift, saturate and predicate.
    pub fn store(&mut self, i: &Ins, v: S) -> R<()> {
        let d = *dst_of(i)?;
        self.store_to(i, &d, v)
    }

    pub fn store_to(&mut self, i: &Ins, d: &Dst, v: S) -> R<()> {
        self.store_lanes(i, d, 0xf, v)
    }

    /// [`Self::store_to`] for a value that has only `lanes` (m3x2, m3x3, m4x3, crs, sincos):
    /// the destination's mask is cut to them, and the other lanes are unaffected (FG-6e).
    fn store_lanes(&mut self, i: &Ins, d: &Dst, lanes: u8, mut v: S) -> R<()> {
        let d = &Dst {
            mask: d.mask & lanes,
            ..*d
        };
        let Some((t, force_sat)) = self.target(d)? else {
            return Ok(());
        };
        let sat = d.sat || force_sat;
        if d.shift != 0 {
            let f = 2f32.powi(i32::from(d.shift.clamp(-3, 3)));
            v = self.calc("mul", &[&v, &S::f(f)]);
        }
        // FG-6e: a write changes only the lanes its mask names (and, predicated, whose predicate
        // lane is true; the lanes: NEEDS-SOURCE, retained), so a write of oD1 without .w leaves
        // oD1.w, and f with it, as they were. m3x2, m3x3 and m4x3 leave the destination's .w
        // unaffected; sincos and crs never write oD1 (a temporary register only): a program
        // that names oD1 with them is refused at parse (FG-6e).
        if let Some(p) = &i.pred {
            if t.ty == reg::OUTPUT_DEPTH {
                return unsupported("predicated write of oDepth");
            }
            if sat {
                v = self.calc_sat("mov", &[&v]);
            }
            let c = S::temp(self.p0).swz(p.swz);
            let cur = t.src();
            let (a, b) = if p.modi == smod::NOT {
                (&cur, &v)
            } else {
                (&v, &cur)
            };
            self.em.op("movc", &t, &[&c, a, b]);
            return Ok(());
        }
        self.em.op_sat("mov", sat, &t, &[&v]);
        Ok(())
    }

    /// `name dst, srcs`, directly into the destination when nothing else applies.
    pub fn emit(&mut self, i: &Ins, name: &str, s: &[&S]) -> R<()> {
        let d = *dst_of(i)?;
        if i.pred.is_none() && d.shift == 0 {
            if let Some((t, fs)) = self.target(&d)? {
                self.em.op_sat(name, d.sat || fs, &t, s);
            }
            return Ok(());
        }
        let v = self.calc(name, s);
        self.store_to(i, &d, v)
    }

    // ---------------------------------------------------------- textures

    /// The dimension of sampler `n` (declaration, else the variant's bound texture).
    pub fn sampler_dim(&mut self, n: u32) -> R<SamplerDim> {
        if n >= 16 || (self.vs && n >= 4) {
            return malformed(format!("sampler s{n}"));
        }
        let mut d = self.dcl_dims[n as usize];
        if d == SamplerDim::None {
            d = self
                .psv
                .sampler_dims
                .get(n as usize)
                .copied()
                .unwrap_or_default();
        }
        if d == SamplerDim::None {
            d = SamplerDim::Tex2D;
        }
        self.samplers[n as usize] = d;
        Ok(d)
    }

    /// Is sampler `n` a pixel-shader sampler bound to a 2D depth texture (a shadow-map
    /// lookup, see [`PsVariant::shadow`])?
    fn shadow_sampler(&self, n: u32) -> bool {
        !self.vs
            && n < 8
            && self.psv.shadow & (1 << n) != 0
            && self.samplers[n as usize] == SamplerDim::Tex2D
    }

    /// Sample texture/sampler `n` at `coord` (lanes x, y[, z]); `swz` swizzles the
    /// result. Returns the scratch temp holding it.
    pub fn sample(&mut self, n: u32, coord: &S, swz: [u8; 4], mode: Sample) -> R<S> {
        self.sampler_dim(n)?;
        let r = self.tmp();
        let bits = swz
            .iter()
            .enumerate()
            .fold(0, |a, (k, &c)| a | u32::from(c & 3) << (2 * k));
        // a texture of PsVariant::replicate: d3d9-tables-o.md OF-11
        let bits = if !self.vs && n < 8 && self.psv.replicate & (1 << n) != 0 {
            0
        } else {
            bits
        };
        let res = Opnd::new(reg::RESOURCE, 4, (1, bits), &[Idx::Imm(n)]);
        let smp = Opnd::new(reg::SAMPLER, 0, (0, 0), &[Idx::Imm(n)]);
        let mut ops = vec![D::temp(r, 0xf).opnd(), coord.opnd(), res, smp];
        if self.shadow_sampler(n) {
            // a depth texture: compare z with the stored depth (the comparison sampler
            // bound with it holds LESSEQUAL); bias and gradients have no comparison form
            // here, an explicit level samples level 0
            ops.push(coord.clone().lane(2).opnd());
            let name = if matches!(mode, Sample::Lod(_)) {
                "sample_c_lz"
            } else {
                "sample_c"
            };
            self.em.raw(name, 0, &ops);
            return Ok(S::temp(r));
        }
        let fill = if n < 16 && !self.vs {
            (self.psv.fill >> (2 * n)) & 3
        } else {
            0
        };
        if fill != 0 {
            // sample unswizzled, fill the missing channels with 1, then swizzle
            ops[2] = Opnd::new(reg::RESOURCE, 4, (1, 0b1110_0100), &[Idx::Imm(n)]);
        }
        let name = match mode {
            // vertex shaders have no derivatives: level 0
            Sample::Auto if self.vs => {
                ops.push(S::f(0.0).opnd());
                "sample_l"
            }
            Sample::Auto => "sample",
            Sample::Bias(b) => {
                ops.push(b.opnd());
                "sample_b"
            }
            Sample::Lod(l) => {
                ops.push(l.opnd());
                "sample_l"
            }
            Sample::Grad(x, y) => {
                ops.push(x.opnd());
                ops.push(y.opnd());
                "sample_d"
            }
        };
        self.em.raw(name, 0, &ops);
        if fill != 0 {
            let mask =
                (if fill & 1 != 0 { 0b0100 } else { 0 }) | (if fill & 2 != 0 { 0b0010 } else { 0 });
            self.em.mov(&D::temp(r, mask), &S::f(1.0));
            return Ok(S::temp(r).swz(swz));
        }
        Ok(S::temp(r))
    }

    fn texld(&mut self, i: &Ins) -> R<()> {
        let coord = self.arg(i, 0)?;
        let s = *src_of(i, 1)?;
        if s.reg.ty != rt::SAMPLER {
            return malformed("texld without a sampler");
        }
        let n = s.reg.num;
        let dim = self.sampler_dim(n)?;
        let v = match i.op {
            op::TEXLDL => self.sample(n, &coord, s.swz, Sample::Lod(coord.clone().lane(3)))?,
            op::TEXLDD => {
                let dx = self.arg(i, 2)?;
                let dy = self.arg(i, 3)?;
                self.sample(n, &coord, s.swz, Sample::Grad(dx, dy))?
            }
            _ if i.ctrl == token::TEXLD_BIAS => {
                self.sample(n, &coord, s.swz, Sample::Bias(coord.clone().lane(3)))?
            }
            _ if i.ctrl == token::TEXLD_PROJECT && dim != SamplerDim::Cube => {
                let c = self.calc("div", &[&coord, &coord.clone().lane(3)]);
                self.sample(n, &c, s.swz, Sample::Auto)?
            }
            _ => self.sample(n, &coord, s.swz, Sample::Auto)?,
        };
        self.store(i, v)
    }

    // -------------------------------------------------------- arithmetic

    fn cmp_ops(ctrl: u8, a: S, b: S) -> R<(&'static str, S, S)> {
        Ok(match ctrl {
            cmp::GT => ("lt", b, a),
            cmp::EQ => ("eq", a, b),
            cmp::GE => ("ge", a, b),
            cmp::LT => ("lt", a, b),
            cmp::NE => ("ne", a, b),
            cmp::LE => ("ge", b, a),
            c => return malformed(format!("comparison {c}")),
        })
    }

    fn matrix(&mut self, i: &Ins, rows: u8, dot: &str) -> R<()> {
        let a = self.arg(i, 0)?;
        let m = *src_of(i, 1)?;
        let t = self.tmp();
        for r in 0..rows {
            let mut row = m;
            row.reg.num += u32::from(r);
            let b = self.src(&row)?;
            self.em.op(dot, &D::temp(t, 1 << r), &[&a, &b]);
        }
        let d = *dst_of(i)?;
        self.store_lanes(i, &d, (1 << rows) - 1, S::temp(t))
    }

    fn lit(&mut self, i: &Ins) -> R<()> {
        let s = self.arg(i, 0)?;
        let t = self.tmp();
        let dt = |m| D::temp(t, m);
        let ts = S::temp(t);
        self.em.op("lt", &dt(0b0011), &[&S::f(0.0), &s]);
        self.em.op("and", &dt(0b0001), &[&ts, &ts.clone().lane(1)]);
        self.em
            .op("max", &dt(0b0100), &[&s.clone().lane(3), &S::f(-128.0)]);
        self.em.op("min", &dt(0b0100), &[&ts, &S::f(128.0)]);
        self.em.op("log", &dt(0b1000), &[&s.clone().lane(1)]);
        self.em.op("mul", &dt(0b1000), &[&ts, &ts.clone().lane(2)]);
        self.em.op("exp", &dt(0b1000), &[&ts]);
        let r = self.tmp();
        self.em.op(
            "movc",
            &D::temp(r, 0b0100),
            &[&ts.clone().lane(0), &ts.clone().lane(3), &S::f(0.0)],
        );
        self.em.op(
            "max",
            &D::temp(r, 0b0010),
            &[&s.clone().lane(0), &S::f(0.0)],
        );
        self.em.mov(&D::temp(r, 0b1001), &S::f(1.0));
        self.store(i, S::temp(r))
    }

    /// vs_1_1 expp: (2^floor(x), frac(x), 2^x, 1).
    fn expp1(&mut self, i: &Ins) -> R<()> {
        let s = self.arg(i, 0)?.lane(3);
        let r = self.tmp();
        self.em.op("round_ni", &D::temp(r, 0b0001), &[&s]);
        self.em.op("exp", &D::temp(r, 0b0001), &[&S::temp(r)]);
        self.em.op("frc", &D::temp(r, 0b0010), &[&s]);
        self.em.op("exp", &D::temp(r, 0b0100), &[&s]);
        self.em.mov(&D::temp(r, 0b1000), &S::f(1.0));
        self.store(i, S::temp(r))
    }

    /// D3D9 `rcp`/`rsq`/`log`/`logp` of zero return `±FLT_MAX` instead of infinity.
    /// Tests `|s| < MIN_POSITIVE` (denormals flush to zero) on the source, never the
    /// result, so fast-math cannot assume finiteness and fold the check away.
    fn finite(&mut self, name: &str, s: &S) -> (S, S) {
        let t = self.tmp();
        let ts = S::temp(t);
        self.em.op(
            "lt",
            &D::temp(t, 1),
            &[&s.clone().abs(), &S::f(f32::MIN_POSITIVE)],
        );
        self.em.op(name, &D::temp(t, 2), &[s]);
        (ts.clone().lane(0), ts.lane(1))
    }

    /// vs_1_1 logp: (exponent, mantissa, log2|x|, 1).
    fn logp1(&mut self, i: &Ins) -> R<()> {
        let s = self.arg(i, 0)?.lane(3).abs();
        let (z, l) = self.finite("log", &s);
        let r = self.tmp();
        let rs = S::temp(r);
        self.em.op("round_ni", &D::temp(r, 0b0001), &[&l]);
        self.em
            .op("exp", &D::temp(r, 0b0010), &[&rs.clone().lane(0).neg()]);
        self.em.op("mul", &D::temp(r, 0b0010), &[&rs, &s]);
        self.em.mov(&D::temp(r, 0b0100), &l);
        self.em.mov(&D::temp(r, 0b1000), &S::f(1.0));
        self.emit(
            i,
            "movc",
            &[&z, &S::f4([-f32::MAX, 1.0, -f32::MAX, 1.0]), &rs],
        )
    }

    fn mova(&mut self, i: &Ins, floor: bool) -> R<()> {
        let d = *dst_of(i)?;
        let s = self.arg(i, 0)?;
        let r = self.calc(if floor { "round_ni" } else { "round_ne" }, &[&s]);
        self.em.op("ftoi", &D::temp(self.a0, d.mask), &[&r]);
        Ok(())
    }

    fn texkill(&mut self, v: S, lanes: u8) -> R<()> {
        let t = self.tmp();
        let ts = S::temp(t);
        self.em.op("lt", &D::temp(t, 0xf), &[&v, &S::f(0.0)]);
        for l in 1..lanes {
            self.em.op(
                "or",
                &D::temp(t, 1),
                &[&ts.clone().lane(0), &ts.clone().lane(l)],
            );
        }
        self.em.raw("discard", NZ, &[ts.lane(0).opnd()]);
        Ok(())
    }

    // ------------------------------------------------------- control flow

    fn frame_temp(&mut self) -> u32 {
        let depth = self.frames.len();
        if self.loop_temps.len() <= depth {
            let t = self.alloc();
            self.loop_temps.push(t);
        }
        self.loop_temps[depth]
    }

    fn begin_loop(&mut self, t: u32, count: &S) {
        let ts = S::temp(t);
        self.em
            .op("imax", &D::temp(t, 2), &[&count.clone().lane(0), &S::u(0)]);
        self.em.op("imin", &D::temp(t, 2), &[&ts, &S::u(255)]);
        self.em.raw("loop", 0, &[]);
        self.em.raw("breakc", 0, &[ts.lane(1).opnd()]);
    }

    fn end_loop(&mut self, want: Flow) -> R<()> {
        if self.flow.pop() != Some(want) {
            return malformed("unbalanced endloop/endrep");
        }
        let Some(f) = self.frames.pop() else {
            return malformed("endloop without a loop");
        };
        let ts = S::temp(f.temp);
        if let Some(step) = f.step {
            self.em
                .op("iadd", &D::temp(f.temp, 1), &[&ts, &step.lane(2)]);
        }
        self.em
            .op("iadd", &D::temp(f.temp, 2), &[&ts, &S::u(u32::MAX)]);
        self.em.raw("endloop", 0, &[]);
        Ok(())
    }

    fn in_loop(&self) -> R<()> {
        if self.frames.is_empty() {
            return malformed("break outside a loop");
        }
        Ok(())
    }

    fn call(&mut self, label: &Src) -> R<()> {
        if label.reg.ty != rt::LABEL {
            return malformed("call without a label");
        }
        let l = label.reg.num;
        let Some(&(a, b)) = self.labels.get(&l) else {
            return malformed(format!("call to undefined label l{l}"));
        };
        if self.calls.contains(&l) {
            return unsupported("recursive subroutine call");
        }
        if self.calls.len() >= MAX_CALL_DEPTH {
            return unsupported("subroutine nesting too deep");
        }
        self.calls.push(l);
        let depth = self.flow.len();
        self.block(a, b)?;
        if self.flow.len() != depth {
            return malformed(format!("unbalanced control flow in subroutine l{l}"));
        }
        self.calls.pop();
        Ok(())
    }

    /// Translate instructions `a..b`.
    fn block(&mut self, a: usize, b: usize) -> R<()> {
        let p = self.p;
        for i in p.ins.get(a..b).unwrap_or(&[]) {
            self.scratch = 0;
            self.ins(i)?;
            if self.em.count > MAX_EMITTED {
                return unsupported("shader too large after subroutine inlining");
            }
        }
        self.scratch = 0;
        Ok(())
    }

    // ------------------------------------------------------- instructions

    fn ins(&mut self, i: &Ins) -> R<()> {
        use op::*;
        match i.op {
            NOP | PHASE | DCL | DEF | DEFI | DEFB => {}
            MOV if self.vs && dst_of(i)?.reg.ty == rt::ADDR => self.mova(i, self.major < 2)?,
            MOVA if self.vs => self.mova(i, false)?,
            MOV => {
                let s = self.arg(i, 0)?;
                self.emit(i, "mov", &[&s])?;
            }
            ADD | MUL | MIN | MAX | DP3 | DP4 => {
                let a = self.arg(i, 0)?;
                let b = self.arg(i, 1)?;
                let name = match i.op {
                    ADD => "add",
                    MUL => "mul",
                    MIN => "min",
                    MAX => "max",
                    DP3 => "dp3",
                    _ => "dp4",
                };
                self.emit(i, name, &[&a, &b])?;
            }
            SUB => {
                let a = self.arg(i, 0)?;
                let b = self.arg(i, 1)?;
                self.emit(i, "add", &[&a, &b.neg()])?;
            }
            MAD => {
                let a = self.arg(i, 0)?;
                let b = self.arg(i, 1)?;
                let c = self.arg(i, 2)?;
                self.emit(i, "mad", &[&a, &b, &c])?;
            }
            FRC => {
                let s = self.arg(i, 0)?;
                self.emit(i, "frc", &[&s])?;
            }
            ABS => {
                let s = self.arg(i, 0)?;
                self.emit(i, "mov", &[&s.abs()])?;
            }
            DSX | DSY if !self.vs => {
                let s = self.arg(i, 0)?;
                self.emit(
                    i,
                    if i.op == DSX {
                        "deriv_rtx"
                    } else {
                        "deriv_rty"
                    },
                    &[&s],
                )?;
            }
            RCP => {
                let s = self.arg(i, 0)?.lane(3);
                let (z, v) = self.finite("rcp", &s);
                self.emit(i, "movc", &[&z, &S::f(f32::MAX), &v])?;
            }
            RSQ => {
                let s = self.arg(i, 0)?.lane(3).abs();
                let (z, v) = self.finite("rsq", &s);
                self.emit(i, "movc", &[&z, &S::f(f32::MAX), &v])?;
            }
            EXP => {
                let s = self.arg(i, 0)?.lane(3);
                self.emit(i, "exp", &[&s])?;
            }
            EXPP if self.major < 2 => self.expp1(i)?,
            EXPP => {
                let s = self.arg(i, 0)?.lane(3);
                self.emit(i, "exp", &[&s])?;
            }
            LOGP if self.major < 2 => self.logp1(i)?,
            LOG | LOGP => {
                let s = self.arg(i, 0)?.lane(3).abs();
                let (z, v) = self.finite("log", &s);
                self.emit(i, "movc", &[&z, &S::f(-f32::MAX), &v])?;
            }
            POW => {
                let a = self.arg(i, 0)?.lane(0).abs();
                let b = self.arg(i, 1)?.lane(0);
                let (z, l) = self.finite("log", &a);
                let l = self.calc("movc", &[&z, &S::f(-f32::MAX), &l]);
                let m = self.calc("mul", &[&l, &b]);
                self.emit(i, "exp", &[&m])?;
            }
            SLT | SGE => {
                let a = self.arg(i, 0)?;
                let b = self.arg(i, 1)?;
                let c = self.calc(if i.op == SLT { "lt" } else { "ge" }, &[&a, &b]);
                self.emit(i, "and", &[&c, &S::f(1.0)])?;
            }
            LRP => {
                let f = self.arg(i, 0)?;
                let a = self.arg(i, 1)?;
                let b = self.arg(i, 2)?;
                let d = self.calc("add", &[&a, &b.clone().neg()]);
                self.emit(i, "mad", &[&f, &d, &b])?;
            }
            CMP => {
                let c = self.arg(i, 0)?;
                let a = self.arg(i, 1)?;
                let b = self.arg(i, 2)?;
                let t = self.calc("ge", &[&c, &S::f(0.0)]);
                self.emit(i, "movc", &[&t, &a, &b])?;
            }
            CND => {
                let c = self.arg(i, 0)?;
                let a = self.arg(i, 1)?;
                let b = self.arg(i, 2)?;
                let d = *dst_of(i)?;
                if self.ps13() && i.coissue && d.mask != 0b1000 {
                    // hardware quirk: a co-issued cnd on the color pipe picks src1
                    self.emit(i, "mov", &[&a])?;
                } else {
                    let c = if self.ps13() { c.lane(0) } else { c };
                    let t = self.calc("lt", &[&S::f(0.5), &c]);
                    self.emit(i, "movc", &[&t, &a, &b])?;
                }
            }
            DP2ADD => {
                let a = self.arg(i, 0)?;
                let b = self.arg(i, 1)?;
                let c = self.arg(i, 2)?.lane(0);
                let t = self.calc("dp2", &[&a, &b]);
                self.emit(i, "add", &[&t, &c])?;
            }
            M4X4 => self.matrix(i, 4, "dp4")?,
            M4X3 => self.matrix(i, 3, "dp4")?,
            M3X4 => self.matrix(i, 4, "dp3")?,
            M3X3 => self.matrix(i, 3, "dp3")?,
            M3X2 => self.matrix(i, 2, "dp3")?,
            LIT => self.lit(i)?,
            DST => {
                let a = self.arg(i, 0)?;
                let b = self.arg(i, 1)?;
                let r = self.tmp();
                self.em.op("mul", &D::temp(r, 0b0010), &[&a, &b]);
                self.em.mov(&D::temp(r, 0b0100), &a);
                self.em.mov(&D::temp(r, 0b1000), &b);
                self.em.mov(&D::temp(r, 0b0001), &S::f(1.0));
                self.store(i, S::temp(r))?;
            }
            CRS => {
                let a = self.arg(i, 0)?;
                let b = self.arg(i, 1)?;
                let (yzx, zxy) = ([1, 2, 0, 3], [2, 0, 1, 3]);
                let r = self.tmp();
                let rd = D::temp(r, 0b0111);
                self.em
                    .op("mul", &rd, &[&a.clone().swz(yzx), &b.clone().swz(zxy)]);
                self.em
                    .op("mad", &rd, &[&a.swz(zxy).neg(), &b.swz(yzx), &S::temp(r)]);
                let d = *dst_of(i)?;
                self.store_lanes(i, &d, 0b0111, S::temp(r))?;
            }
            SGN => {
                let s = self.arg(i, 0)?;
                let pos = self.calc("lt", &[&S::f(0.0), &s]);
                let neg = self.calc("lt", &[&s, &S::f(0.0)]);
                let v = self.calc("iadd", &[&neg, &pos.neg()]);
                self.emit(i, "itof", &[&v])?;
            }
            NRM => {
                let s = self.arg(i, 0)?;
                let t = self.tmp();
                let ts = S::temp(t);
                self.em.op("dp3", &D::temp(t, 1), &[&s, &s]);
                self.em.op("rsq", &D::temp(t, 2), &[&ts.clone().lane(0)]);
                self.em.op(
                    "movc",
                    &D::temp(t, 2),
                    &[&ts.clone().lane(0), &ts, &S::f(0.0)],
                );
                self.emit(i, "mul", &[&s, &ts.lane(1)])?;
            }
            SINCOS => {
                let s = self.arg(i, 0)?.lane(0);
                let r = self.tmp();
                self.em.raw(
                    "sincos",
                    0,
                    &[D::temp(r, 2).opnd(), D::temp(r, 1).opnd(), s.opnd()],
                );
                let d = *dst_of(i)?;
                self.store_lanes(i, &d, 0b0011, S::temp(r))?;
            }
            SETP => {
                let a = self.arg(i, 0)?;
                let b = self.arg(i, 1)?;
                let d = *dst_of(i)?;
                if d.reg.ty != rt::PREDICATE {
                    return malformed("setp without a p0 destination");
                }
                let (name, a, b) = Self::cmp_ops(i.ctrl, a, b)?;
                self.em.op(name, &D::temp(self.p0, d.mask), &[&a, &b]);
            }
            TEX if self.major >= 2 => self.texld(i)?,
            TEXLDL | TEXLDD => self.texld(i)?,
            TEXKILL if !self.ps1x() => {
                let d = *dst_of(i)?;
                let s = Src {
                    reg: d.reg,
                    rel: d.rel,
                    swz: [0, 1, 2, 3],
                    modi: 0,
                };
                let v = self.src(&s)?;
                self.texkill(v, 4)?;
            }
            IF => {
                let (c, nz) = self.bool_src(src_of(i, 0)?)?;
                self.em.raw("if", if nz { NZ } else { 0 }, &[c.opnd()]);
                self.flow.push(Flow::If);
            }
            IFC => {
                let a = self.arg(i, 0)?.lane(0);
                let b = self.arg(i, 1)?.lane(0);
                let (name, a, b) = Self::cmp_ops(i.ctrl, a, b)?;
                let t = self.calc(name, &[&a, &b]);
                self.em.raw("if", NZ, &[t.lane(0).opnd()]);
                self.flow.push(Flow::If);
            }
            ELSE => {
                if self.flow.pop() != Some(Flow::If) {
                    return malformed("else without if");
                }
                self.em.raw("else", 0, &[]);
                self.flow.push(Flow::Else);
            }
            ENDIF => {
                if !matches!(self.flow.pop(), Some(Flow::If | Flow::Else)) {
                    return malformed("endif without if");
                }
                self.em.raw("endif", 0, &[]);
            }
            REP => {
                let t = self.frame_temp();
                let c = self.int_src(src_of(i, 0)?)?;
                self.begin_loop(t, &c);
                self.frames.push(Frame {
                    temp: t,
                    step: None,
                });
                self.flow.push(Flow::Rep);
            }
            LOOP => {
                let t = self.frame_temp();
                let c = self.int_src(src_of(i, 1)?)?;
                self.em.mov(&D::temp(t, 1), &c.clone().lane(1));
                self.begin_loop(t, &c);
                self.frames.push(Frame {
                    temp: t,
                    step: Some(c),
                });
                self.flow.push(Flow::Loop);
            }
            ENDREP => self.end_loop(Flow::Rep)?,
            ENDLOOP => self.end_loop(Flow::Loop)?,
            BREAK => {
                self.in_loop()?;
                self.em.raw("break", 0, &[]);
            }
            BREAKC => {
                self.in_loop()?;
                let a = self.arg(i, 0)?.lane(0);
                let b = self.arg(i, 1)?.lane(0);
                let (name, a, b) = Self::cmp_ops(i.ctrl, a, b)?;
                let t = self.calc(name, &[&a, &b]);
                self.em.raw("breakc", NZ, &[t.lane(0).opnd()]);
            }
            BREAKP => {
                self.in_loop()?;
                let (c, nz) = self.bool_src(src_of(i, 0)?)?;
                self.em.raw("breakc", if nz { NZ } else { 0 }, &[c.opnd()]);
            }
            CALL => {
                let l = *src_of(i, 0)?;
                self.call(&l)?;
            }
            CALLNZ => {
                let l = *src_of(i, 0)?;
                let (c, nz) = self.bool_src(src_of(i, 1)?)?;
                self.em.raw("if", if nz { NZ } else { 0 }, &[c.opnd()]);
                self.call(&l)?;
                self.em.raw("endif", 0, &[]);
            }
            RET | LABEL => return malformed("ret/label inside a function body"),
            TEXM3X3DIFF => return unsupported("texm3x3diff"),
            _ if self.ps1x() => self.ps1(i)?,
            o => {
                return malformed(format!("{} not valid in this shader", token::name(o)));
            }
        }
        Ok(())
    }

    // --------------------------------------------------- prologue/epilogue

    fn prologue(&mut self) -> R<()> {
        if self.vs {
            self.a0 = self.alloc();
            self.pos = self.alloc();
            self.em.mov(&D::temp(self.pos, 0xf), &S::f(0.0));
            for o in self.output_regs() {
                self.em.mov(&D::out(o, 0xf), &S::f(0.0));
            }
            // FG-6d: a vs_3_0 shader without a fog output fogs with f = 0, the zero every
            // output starts with (its FOG0 is one of the extra outputs)
            if self.major < 3 {
                // an unwritten oD0 is white (Windows; d3d9-tables.md section R).
                self.em.mov(&D::out(1, 0xf), &S::f(1.0));
            }
            // integer vertex elements (UBYTE4, SHORT2/4): the layout feeds their integer
            // bits; D3D9 shaders read the float values
            let (uin, sin) = self.int_in;
            let conv: Vec<u32> = self
                .vs_in
                .iter()
                .map(|x| x.1)
                .filter(|n| (uin | sin) & (1 << n) != 0)
                .collect();
            for n in conv {
                let t = self.alloc();
                let op = if sin & (1 << n) != 0 { "itof" } else { "utof" };
                self.em.op(op, &D::temp(t, 0xf), &[&S::input(n)]);
                self.vs_conv.insert(n, t);
            }
            // packed 10:10:10 elements (UDEC3, DEC3N): the layout feeds the 32-bit word;
            // D3D9 reads (x, y, z, 1), DEC3N's components / 511 clamped to -1
            let PackedInputs { udec3, dec3n } = self.packed;
            let packed: Vec<u32> = self
                .vs_in
                .iter()
                .map(|x| x.1)
                .filter(|n| (udec3 | dec3n) & (1 << n) != 0 && !self.vs_conv.contains_key(n))
                .collect();
            for n in packed {
                let t = self.alloc();
                let signed = dec3n & (1 << n) != 0;
                let (bfe, conv) = if signed {
                    ("ibfe", "itof")
                } else {
                    ("ubfe", "utof")
                };
                self.em.op(
                    bfe,
                    &D::temp(t, 0b0111),
                    &[
                        &S::u4([10, 10, 10, 0]),
                        &S::u4([0, 10, 20, 0]),
                        &S::input(n).swz([0, 0, 0, 0]),
                    ],
                );
                self.em.op(conv, &D::temp(t, 0b0111), &[&S::temp(t)]);
                if signed {
                    self.em.op(
                        "mul",
                        &D::temp(t, 0b0111),
                        &[&S::temp(t), &S::f(1.0 / 511.0)],
                    );
                    self.em
                        .op("max", &D::temp(t, 0b0111), &[&S::temp(t), &S::f(-1.0)]);
                }
                self.em.mov(&D::temp(t, 0b1000), &S::f(1.0));
                self.vs_conv.insert(n, t);
            }
            let declares_psize = self.vs3_out.iter().any(|x| x.0.usage == usage::PSIZE);
            if self.major < 3 || !declares_psize {
                let t = self.alloc();
                let size = self.vmm(vs_vmm::POINT_SIZE).lane(0);
                self.em.mov(&D::temp(t, 1), &size);
                self.psize_t = Some(t);
            }
            if self.major < 3 {
                let (d1, f) = (self.alloc(), self.alloc());
                self.em.mov(&D::temp(d1, 0xf), &S::f(0.0));
                // FG-6e: an oFog write that does not run gives f = 1 (Windows defines no value; OWN)
                self.em.mov(&D::temp(f, 0xf), &S::f(1.0));
                self.legacy_t = Some((d1, f));
            }
        } else {
            self.oc0 = self.alloc();
            self.em.mov(&D::temp(self.oc0, 0xf), &S::f(0.0));
            if self.ps13() {
                // t# start as their texture coordinates (until a tex op overwrites them)
                let p = self.p;
                let mut used = 0u32;
                for i in &p.ins {
                    for r in i
                        .dst
                        .iter()
                        .map(|d| d.reg)
                        .chain(i.src.iter().map(|s| s.reg))
                    {
                        if r.ty == rt::TEXTURE && r.num < 8 {
                            used |= 1 << r.num;
                        }
                    }
                }
                for n in 0..8 {
                    self.tex_t[n] = self.alloc();
                    if used & (1 << n) != 0 {
                        let tc = self.texcoord(n as u32)?;
                        self.em.mov(&D::temp(self.tex_t[n], 0xf), &tc);
                    }
                }
            }
            if self.ps1x() {
                self.tm = self.alloc();
            }
            let merged: Vec<(u32, u32)> = self.ps3_merged.iter().map(|(a, b)| (*a, *b)).collect();
            for (r, t) in merged {
                let decl: Vec<u8> = self
                    .ps3_in
                    .iter()
                    .filter(|x| x.1 == r)
                    .map(|x| x.2)
                    .collect();
                self.ps_used |= 1 << (PS3_INPUT + r);
                self.em.mov(&D::temp(t, 0xf), &S::f(0.0));
                for m in decl {
                    self.em.mov(&D::temp(t, m), &S::input(PS3_INPUT + r));
                }
            }
        }
        self.p0 = self.alloc();
        Ok(())
    }

    /// Vertex output registers besides position.
    fn output_regs(&self) -> Vec<u32> {
        if self.major < 3 {
            let mut v: Vec<u32> = (1..=LEGACY_OUTPUTS.len() as u32).collect();
            let extra = self
                .extra
                .iter()
                .filter(|s| !LEGACY_OUTPUTS.contains(s))
                .count() as u32;
            v.extend((0..extra).map(|k| VS3_EXTRA + k));
            v
        } else {
            let mut v: Vec<u32> = self.vs3_out.iter().map(|x| 1 + x.1).collect();
            v.sort_unstable();
            v.dedup();
            let extra = self.vs3_extra().len() as u32;
            v.extend((0..extra).map(|k| VS3_EXTRA + k));
            v
        }
    }

    fn vs3_extra(&self) -> Vec<Semantic> {
        let mut v = Vec::new();
        for s in &self.extra {
            if !self.vs3_out.iter().any(|x| x.0 == *s)
                && *s != Semantic::new(usage::POSITION, 0)
                && !v.contains(s)
            {
                v.push(*s);
            }
        }
        v
    }

    fn vs_epilogue(&mut self) {
        if let Some(t) = self.psize_t {
            let p = self.vmm(vs_vmm::POINT_SIZE);
            let ts = S::temp(t).lane(0);
            self.em
                .op("max", &D::temp(t, 1), &[&ts, &p.clone().lane(1)]);
            self.em.op("min", &D::temp(t, 1), &[&ts, &p.lane(2)]);
            let reg = if self.major < 3 {
                abi::PSIZE_OUTPUT
            } else {
                abi::VS3_PSIZE_OUTPUT
            };
            self.em.mov(&D::out(reg, 1), &ts);
        }
        let pos = S::temp(self.pos);
        if let Some((d1, f)) = self.legacy_t {
            // FOG0.x: FG-6d, oFog.x clamped to 0 to 1 per vertex, from the program text (FG-6e);
            // FG-6e, without oFog oD1.w as the shader left it: the .w of the last write that ran
            // and named .w, or the 0 the temp starts with when none did (Windows defines no value
            // there; OWN)
            let fog = if self.wrote_fog {
                S::temp(f).lane(0)
            } else {
                S::temp(d1).lane(3)
            };
            self.em.op_sat("mov", true, &D::out(11, 1), &[&fog]);
            // FG-9: v1 is oD1 as written, its alpha included, with fog on and off; oFog does not
            // reach it
            self.em.mov(&D::out(2, 0xf), &S::temp(d1));
            // FG-7b, FG-7c: the clip z and w, for z-based table fog (PsVariant::fog_z)
            self.em
                .mov(&D::out(11, 0b0110), &pos.clone().swz([2, 2, 3, 3]));
        }
        for i in 0..u32::from(self.clip) {
            let plane = self.vmm(vs_vmm::CLIP_PLANES + i);
            self.em.op(
                "dp4",
                &D::out(abi::CLIP_OUTPUT + i / 4, 1 << (i % 4)),
                &[&pos, &plane],
            );
        }
        let fix = self.vmm(vs_vmm::POS_FIXUP);
        self.em.op(
            "mad",
            &D::temp(self.pos, 0b0011),
            &[&fix, &pos.clone().lane(3), &pos],
        );
        self.em.mov(&D::out(0, 0xf), &pos);
    }

    /// Fog after a ps_1_x to ps_2_x shader (docs/specs/d3d9-tables.md FG-8: none after
    /// ps_3_0): oC0's red, green and blue become
    /// `f oC0 + (1 - f) FOG_COLOR` (FG-4), f the vertex fog factor (FG-6) or table fog of the
    /// pixel's depth (FG-7).
    fn ps_fog(&mut self) {
        let mode = match self.psv.fog {
            Fog::None => return,
            Fog::Vertex => fog::NONE,
            Fog::Exp => fog::EXP,
            Fog::Exp2 => fog::EXP2,
            Fog::Linear => fog::LINEAR,
        };
        let q = self.tmp();
        if mode == fog::NONE {
            self.ps_used |= 1 << PS_FOG;
            self.em
                .op_sat("mov", true, &D::temp(q, 1), &[&S::input(PS_FOG).lane(0)]);
        } else {
            let d = D::temp(q, 8);
            if self.psv.fog_w {
                // FG-7a: w-fog
                self.ps_used |= 1 << PS_POS;
                self.em.mov(&d, &S::input(PS_POS).lane(3));
            } else if self.psv.fog_z {
                // FG-7b, FG-7c: the device z from the clip z and w of FOG0
                self.ps_used |= 1 << PS_FOG;
                let i = S::input(PS_FOG);
                self.em.op("div", &d, &[&i.clone().lane(1), &i.lane(2)]);
            } else {
                self.ps_used |= 1 << PS_POS;
                self.em.mov(&d, &S::input(PS_POS).lane(2));
            }
            let p = self.vmm(ps_vmm::FOG_PARAMS);
            let params = |s: &str| p.clone().lane("xyzw".find(s).unwrap_or(0) as u8).opnd();
            let d = S::temp(q).lane(3).opnd();
            crate::ff::fog_factor(&mut self.em.a, mode, true, d, &params, q);
        }
        let fc = self.vmm(ps_vmm::FOG_COLOR);
        let t = self.tmp();
        self.em.op(
            "add",
            &D::temp(t, 0b0111),
            &[&S::temp(self.oc0), &fc.clone().neg()],
        );
        self.em.op(
            "mad",
            &D::temp(self.oc0, 0b0111),
            &[&S::temp(t), &S::temp(q).lane(0), &fc],
        );
    }

    fn ps_epilogue(&mut self) -> R<()> {
        if self.ps1x() {
            // r0 is the color output (clamped, as D3D9 hardware does)
            self.targets |= 1;
            self.em
                .op_sat("mov", true, &D::temp(self.oc0, 0xf), &[&S::temp(0)]);
        }
        let c = S::temp(self.oc0);
        if self.major < 3 {
            self.ps_fog();
        }
        match self.psv.alpha_test {
            0 | abi::cmp::ALWAYS => {}
            abi::cmp::NEVER => self.em.raw("discard", NZ, &[S::u(u32::MAX).opnd()]),
            func => {
                // compare at 8-bit precision, like ALPHAREF (0..255)
                let q = self.tmp();
                let qs = S::temp(q);
                let r = self.vmm(ps_vmm::ALPHA_REF);
                self.em
                    .op_sat("mov", true, &D::temp(q, 1), &[&c.clone().lane(3)]);
                self.em.mov(&D::temp(q, 2), &r.lane(0));
                self.em.op("mul", &D::temp(q, 3), &[&qs, &S::f(255.0)]);
                self.em.op("round_ne", &D::temp(q, 3), &[&qs]);
                let (a, rf) = (qs.clone().lane(0), qs.clone().lane(1));
                // discard when the test fails
                let (name, x, y) = match func {
                    abi::cmp::LESS => ("ge", a, rf),
                    abi::cmp::EQUAL => ("ne", a, rf),
                    abi::cmp::LESSEQUAL => ("lt", rf, a),
                    abi::cmp::GREATER => ("ge", rf, a),
                    abi::cmp::NOTEQUAL => ("eq", a, rf),
                    abi::cmp::GREATEREQUAL => ("lt", a, rf),
                    f => return malformed(format!("alpha test function {f}")),
                };
                self.em.op(name, &D::temp(q, 4), &[&x, &y]);
                self.em.raw("discard", NZ, &[qs.lane(2).opnd()]);
            }
        }
        self.targets |= 1;
        self.em.mov(&D::out(0, 0xf), &c);
        Ok(())
    }

    // ----------------------------------------------------------- assembly

    fn run(mut self) -> R<(Vec<u8>, ShaderInfo)> {
        self.scan()?;
        self.prologue()?;
        let end = self.main_end;
        self.block(0, end)?;
        if let Some(f) = self.flow.last() {
            return malformed(format!("unterminated {f:?}"));
        }
        if self.vs {
            self.vs_epilogue();
        } else {
            self.ps_epilogue()?;
        }
        self.em.raw("ret", 0, &[]);
        self.finish()
    }

    fn finish(self) -> R<(Vec<u8>, ShaderInfo)> {
        let kind = if self.vs {
            ShaderKind::Vertex
        } else {
            ShaderKind::Pixel
        };
        let float_constants = if self.rel_c {
            if self.vs {
                VS_FLOAT_CONSTANTS
            } else {
                PS_FLOAT_CONSTANTS
            }
        } else {
            self.max_c
        };
        let mut d = Asm::new(kind, 5, 0);
        if float_constants > 0 {
            d.insc(
                "dcl_constant_buffer",
                u32::from(self.rel_c),
                &[Opnd::src(
                    reg::CONSTANT_BUFFER,
                    &[CB_FLOAT, float_constants],
                    "xyzw",
                )],
            );
        }
        if self.int_bool {
            d.ins(
                "dcl_constant_buffer",
                &[Opnd::src(
                    reg::CONSTANT_BUFFER,
                    &[CB_INTBOOL, INTBOOL_REGISTERS],
                    "xyzw",
                )],
            );
        }
        if self.cb2 {
            let size = if self.vs { vs_vmm::SIZE } else { ps_vmm::SIZE };
            d.ins(
                "dcl_constant_buffer",
                &[Opnd::src(reg::CONSTANT_BUFFER, &[CB_VMM, size], "xyzw")],
            );
        }
        for (n, dim) in self.samplers.iter().enumerate() {
            let rdim = match dim {
                SamplerDim::None => continue,
                SamplerDim::Tex2D => 3,
                SamplerDim::Cube => 6,
                SamplerDim::Volume => 5,
            };
            d.full(
                "dcl_sampler",
                // D3D10_SB_SAMPLER_MODE_COMPARISON for shadow-map lookups
                u32::from(self.shadow_sampler(n as u32)),
                &[],
                &[Opnd::bare(reg::SAMPLER, &[n as u32])],
                &[],
            );
            d.full(
                "dcl_resource",
                rdim,
                &[],
                &[Opnd::bare(reg::RESOURCE, &[n as u32])],
                &[0x5555],
            );
        }
        let mut info = ShaderInfo {
            vertex: self.vs,
            major: self.major,
            minor: self.minor,
            float_constants,
            int_bool: self.int_bool,
            samplers: self.samplers,
            targets: if self.vs { 0 } else { self.targets },
            depth: self.depth,
            ..Default::default()
        };
        if self.rel_c {
            info.defs = self
                .fdefs
                .iter()
                .map(|(r, v)| (*r, v.map(f32::from_bits)))
                .collect();
        }
        let mut ins: Vec<Sig<'static>> = Vec::new();
        let mut outs: Vec<Sig<'static>> = Vec::new();
        if self.vs {
            let mut vin = self.vs_in.clone();
            vin.sort_by_key(|x| x.1);
            for (s, r) in &vin {
                ins.push(Sig::f(
                    abi::usage_name(s.usage),
                    u32::from(s.index),
                    0,
                    *r,
                    0xf,
                ));
                d.ins("dcl_input", &[Opnd::dst(reg::INPUT, &[*r], "xyzw")]);
            }
            info.inputs = vin;
            outs.push(Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf));
            d.full(
                "dcl_output_siv",
                0,
                &[],
                &[Opnd::dst(reg::OUTPUT, &[0], "xyzw")],
                &[sv::POSITION],
            );
            let mut list: Vec<(Semantic, u32)> = Vec::new();
            if self.major < 3 {
                for (k, s) in LEGACY_OUTPUTS.iter().enumerate() {
                    list.push((*s, 1 + k as u32));
                }
                let extra: Vec<Semantic> = self
                    .extra
                    .iter()
                    .filter(|s| !LEGACY_OUTPUTS.contains(s))
                    .copied()
                    .collect();
                for (k, s) in extra.iter().enumerate() {
                    list.push((*s, VS3_EXTRA + k as u32));
                }
            } else {
                for (s, r, _) in &self.vs3_out {
                    if !list.iter().any(|x| x.0 == *s) {
                        list.push((*s, 1 + r));
                    }
                }
                for (k, s) in self.vs3_extra().iter().enumerate() {
                    list.push((*s, VS3_EXTRA + k as u32));
                }
            }
            let limit = if self.clip > 0 {
                abi::CLIP_OUTPUT
            } else {
                MAX_IO
            };
            for (s, r) in &list {
                if *r >= limit {
                    return unsupported("too many vertex outputs");
                }
                outs.push(Sig::f(
                    abi::usage_name(s.usage),
                    u32::from(s.index),
                    0,
                    *r,
                    0xf,
                ));
            }
            let mut regs: Vec<u32> = list.iter().map(|x| x.1).collect();
            regs.sort_unstable();
            regs.dedup();
            for r in regs {
                d.ins("dcl_output", &[Opnd::dst(reg::OUTPUT, &[r], "xyzw")]);
            }
            if self.psize_t.is_some() {
                let r = if self.major < 3 {
                    abi::PSIZE_OUTPUT
                } else {
                    abi::VS3_PSIZE_OUTPUT
                };
                outs.push(Sig::f("PSIZE", 0, 0, r, 0x1));
                d.ins("dcl_output", &[Opnd::dst(reg::OUTPUT, &[r], "x")]);
            }
            for (r, index, mask) in abi::clip_outputs(self.clip) {
                outs.push(Sig::f("SV_ClipDistance", index, sv::CLIP_DISTANCE, r, mask));
                d.full(
                    "dcl_output_siv",
                    0,
                    &[],
                    &[Opnd::dst(
                        reg::OUTPUT,
                        &[r],
                        &"xyzw"[..mask.count_ones() as usize],
                    )],
                    &[sv::CLIP_DISTANCE],
                );
            }
            info.varyings = list.iter().map(|x| x.0).collect();
        } else {
            ins.push(Sig::f("SV_Position", 0, sv::POSITION, PS_POS, 0xf));
            if self.ps_used & (1 << PS_POS) != 0 {
                d.insc(
                    "dcl_input_ps_siv",
                    4,
                    &[Opnd::dst(reg::INPUT, &[PS_POS], "xyzw")],
                );
            }
            if self.ps_used & (1 << PS_FACE) != 0 {
                ins.push(Sig("SV_IsFrontFace", 0, sv::IS_FRONT_FACE, 1, PS_FACE, 0x1));
            }
            // (semantic, register, mask, centroid)
            let mut list: Vec<(Semantic, u32, u8, bool)> = Vec::new();
            if self.major < 3 {
                for k in 0..2 {
                    if self.ps_used & (1 << (PS_COLOR + k)) != 0 {
                        list.push((
                            Semantic::new(usage::COLOR, k as u8),
                            PS_COLOR + k,
                            0xf,
                            self.ps2_centroid & (1 << k) != 0,
                        ));
                    }
                }
                for k in 0..8 {
                    if self.ps_used & (1 << (PS_TEXCOORD + k)) != 0 {
                        list.push((
                            Semantic::new(usage::TEXCOORD, k as u8),
                            PS_TEXCOORD + k,
                            0xf,
                            self.ps2_centroid & (4 << k) != 0,
                        ));
                    }
                }
                if self.ps_used & (1 << PS_FOG) != 0 {
                    list.push((Semantic::new(usage::FOG, 0), PS_FOG, 0xf, false));
                }
            } else {
                for (s, r, m, c) in &self.ps3_in {
                    if list.iter().any(|x| x.0 == *s) {
                        continue;
                    }
                    let packed = self.ps3_merged.contains_key(r);
                    let mask = if packed && *m != 0 { *m } else { 0xf };
                    list.push((*s, PS3_INPUT + r, mask, *c));
                }
            }
            for (s, r, m, centroid) in &list {
                let name = if self.psv.point_sprite && s.usage == usage::TEXCOORD {
                    abi::POINTCOORD
                } else {
                    abi::usage_name(s.usage)
                };
                ins.push(Sig::f(name, u32::from(s.index), 0, *r, *m));
                let mode = if self.psv.flat && s.usage == usage::COLOR {
                    1
                } else if *centroid {
                    3
                } else {
                    2
                };
                d.insc(
                    "dcl_input_ps",
                    mode,
                    &[Opnd::dst(reg::INPUT, &[*r], "xyzw")],
                );
            }
            info.varyings = list.iter().map(|x| x.0).collect();
            for n in 0..4u32 {
                if self.targets & (1 << n) != 0 {
                    outs.push(Sig::f("SV_Target", n, 0, n, 0xf));
                    d.ins("dcl_output", &[Opnd::dst(reg::OUTPUT, &[n], "xyzw")]);
                }
            }
            if self.depth {
                outs.push(Sig::f("SV_Depth", 0, 0, u32::MAX, 0x1));
                d.ins("dcl_output", &[Opnd::scalar(reg::OUTPUT_DEPTH, &[])]);
            }
        }
        d.full("dcl_temps", 0, &[], &[], &[self.high]);
        let bytes = container_of(&d, &self.em.a, &ins, &outs);
        Ok((bytes, info))
    }
}

/// Sampling flavours.
pub(super) enum Sample {
    Auto,
    Bias(S),
    Lod(S),
    Grad(S, S),
}

pub(super) fn dst_of(i: &Ins) -> R<&Dst> {
    i.dst
        .as_ref()
        .ok_or_else(|| Error::Malformed(format!("{} without a destination", token::name(i.op))))
}

pub(super) fn src_of(i: &Ins, n: usize) -> R<&Src> {
    i.src
        .get(n)
        .ok_or_else(|| Error::Malformed(format!("{} lacks source {n}", token::name(i.op))))
}

pub(super) fn translate(p: &Program, var: Variant<'_>) -> R<(Vec<u8>, ShaderInfo)> {
    Tr::new(p, var).run()
}
