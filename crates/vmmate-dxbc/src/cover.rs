//! Pure DXBC (SM4/SM5.0) shader coverage analyzer and CPU vertex-position evaluator
//! for G-COVER.
//!
//! Boundary: this module owns strictly DXBC bytecode -> clip-space positions (`[f32; 4]`)
//! and pixel-shader unconditional-write metadata. Screen-space viewport/scissor/culling
//! and watertight triangle coverage live in `vmmate-gpu::cover`.
//!
//! Soundness invariant: every uncertain, malformed, SM5.1, control-flow, or unmodeled
//! shader returns `VsCover::Unprovable(_)` (or conservative `PsCover` flags).

use crate::opcodes::reg;
use crate::program::{self, Instruction, Operand, Select};
use crate::{Container, ShaderKind, SigElement, program_header};

/// Cached per-shader coverage analysis result.
#[derive(Debug, Clone)]
pub enum ShaderCover {
    Pixel(PsCover),
    Vertex(VsCover),
    Other,
}

/// Static pixel-shader properties needed to prove unconditional fragment writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PsCover {
    /// True if any `discard` instruction exists in the shader.
    pub has_discard: bool,
    /// True if the shader writes `SV_Coverage` (`oMask`).
    pub writes_coverage: bool,
    /// True if the shader writes `SV_Depth*` (`oDepth*`) or `SV_StencilRef` (`oStencilRef`).
    pub writes_depth: bool,
}

impl PsCover {
    /// Conservative fallback when a pixel shader cannot be parsed.
    pub const CONSERVATIVE: Self = Self {
        has_discard: true,
        writes_coverage: true,
        writes_depth: true,
    };

    /// True iff no fragment can be discarded or have coverage/depth altered by the PS.
    pub fn is_unconditional(self) -> bool {
        !self.has_discard && !self.writes_coverage && !self.writes_depth
    }
}

/// Why a vertex shader's `SV_Position` output could not be statically proved/evaluated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VsReject {
    Malformed,
    Sm51,
    HasClipOrCull,
    WritesLayerOrViewport,
    NoPosition,
    UnsupportedInput,
    TooManyTemps,
    ControlFlow,
    UnsupportedOp,
    UnsupportedOperand,
    TooComplex,
    PartialPosition,
    NonFiniteStatic,
}

/// Pre-evaluated clip-space positions and per-component FP uncertainty bounds (`|gpu - cpu|`)
/// for a static (`SV_VertexID`-only) vertex shader (`vertex_id = 0..6`).
#[derive(Debug, Clone)]
pub struct StaticVerts {
    /// `None` for any `vertex_id` that would read OOB from `icb` or produce a non-finite position.
    pub pos: [Option<[f32; 4]>; 6],
    /// Conservative per-component upper bound on `|gpu - cpu|` in clip space (`0.0` = bit-exact).
    pub err: [[f64; 4]; 6],
}

/// Vertex-shader coverage representation.
#[derive(Debug, Clone)]
pub enum VsCover {
    /// Cannot safely evaluate `SV_Position` on the CPU.
    Unprovable(VsReject),
    /// `SV_Position` depends only on `SV_VertexID` (and immediates / `icb`), pre-evaluated
    /// once for `vertex_id = 0..6` (boxed to keep `VsCover` / `ShaderCover` compact).
    Static(Box<StaticVerts>),
    /// Compact backward-sliced straight-line program computing `SV_Position`.
    Eval(Box<PosProgram>),
}

/// Maximum number of temporary registers (`dcl_temps`) supported by the slice evaluator.
pub const MAX_TEMPS: usize = 64;
/// Maximum number of sliced instructions executed per vertex.
pub const MAX_SLICE_OPS: usize = 64;
/// Maximum number of rows in an immediate constant buffer (`icb`).
pub const MAX_ICB_ROWS: usize = 256;
/// Maximum number of vertex input registers (`v0..v31`).
pub const MAX_INPUTS: usize = 32;
/// Maximum number of constant buffer slots (`cb0..cb13`).
pub const MAX_CB_SLOTS: usize = 14;

/// Compact backward-sliced vertex-position program (typeless `[u32; 4]` registers).
#[derive(Debug, Clone)]
pub struct PosProgram {
    /// Bitmask of user vertex input registers (`v#`, bit `r`) read by the slice.
    pub used_inputs: u32,
    /// Bitmask of constant buffer slots (`cb#`, bit `s`) read by the slice.
    pub used_cbs: u16,
    /// Highest static row + 1 read per CB slot (`u32::MAX` if dynamically indexed).
    pub cb_max_row: [u32; MAX_CB_SLOTS],
    /// Declared row count from `dcl_constant_buffer cb#[len]` (0 = undeclared).
    pub cb_decl_size: [u32; MAX_CB_SLOTS],
    /// Whether the slice reads `SV_VertexID`.
    pub uses_vertex_id: bool,
    /// Whether the slice reads `SV_InstanceID`.
    pub uses_instance_id: bool,
    sv_vertex_id: Option<(u8, u8)>,
    sv_instance_id: Option<(u8, u8)>,
    temp_count: u8,
    icb: Vec<[u32; 4]>,
    ops: Vec<SliceOp>,
}

#[derive(Debug, Clone, Copy)]
enum RelIndex {
    Temp(u8, u8),
    Input(u8, u8),
}

#[derive(Debug, Clone, Copy)]
enum SrcKind {
    Temp(u8),
    Input(u8),
    Imm([u32; 4]),
    Icb {
        imm: u32,
        rel: Option<RelIndex>,
    },
    Cb {
        slot: u8,
        imm: u32,
        rel: Option<RelIndex>,
    },
}

#[derive(Debug, Clone, Copy)]
struct Src {
    kind: SrcKind,
    swizzle: [u8; 4],
    modifier: u8,
}

#[derive(Debug, Clone, Copy)]
enum Dst {
    Null,
    Temp(u8, u8),
    PosOut(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpCode {
    Mov,
    Movc,
    Add,
    Mul,
    Mad,
    Div,
    Rcp,
    Dp2,
    Dp3,
    Dp4,
    Min,
    Max,
    Frc,
    RoundNe,
    RoundNi,
    RoundPi,
    RoundZ,
    Sqrt,
    Eq,
    Ne,
    Lt,
    Ge,
    Iadd,
    Ineg,
    Imul,
    Imad,
    Umul,
    Umad,
    Udiv,
    And,
    Or,
    Xor,
    Not,
    Ishl,
    Ishr,
    Ushr,
    Ieq,
    Ine,
    Ilt,
    Ige,
    Ult,
    Uge,
    Imin,
    Imax,
    Umin,
    Umax,
    Ubfe,
    Ibfe,
    Bfi,
    Itof,
    Utof,
    Ftoi,
    Ftou,
}

#[derive(Debug, Clone, Copy)]
struct SliceOp {
    op: OpCode,
    saturate: bool,
    dst0: Dst,
    dst1: Dst,
    srcs: [Src; 4],
}

const ZERO_SRC: Src = Src {
    kind: SrcKind::Imm([0; 4]),
    swizzle: [0, 1, 2, 3],
    modifier: 0,
};

impl PosProgram {
    /// Evaluate `SV_Position` for one vertex using typeless `[u32; 4]` inputs and CB rows.
    ///
    /// - `inputs`: raw `[u32; 4]` words per `v#` register (only registers in `used_inputs` are read).
    /// - `sv_vertex_id`: D3D11 `SV_VertexID` (0-based for non-indexed, raw index for indexed).
    /// - `sv_instance_id`: D3D11 `SV_InstanceID` (0 for single-instance draws).
    /// - `read_cb`: callback returning raw `[u32; 4]` words for `(slot, row)` (OOB returns `[0; 4]`).
    pub fn eval_vertex(
        &self,
        inputs: &[[u32; 4]; MAX_INPUTS],
        sv_vertex_id: u32,
        sv_instance_id: u32,
        read_cb: impl Fn(usize, usize) -> [u32; 4],
    ) -> Option<[f32; 4]> {
        self.eval_vertex_with_err(inputs, sv_vertex_id, sv_instance_id, read_cb)
            .map(|(pos, _)| pos)
    }

    /// Evaluate `SV_Position` together with a conservative per-lane upper bound `err: [f64; 4]`
    /// on `|gpu - cpu|` clip-space divergence (due to FMA contraction, `dot()` reduction order,
    /// division rounding, or canceling matrix terms).
    ///
    /// Returns `None` if an ICB or relative CB index is out of bounds, a non-exact (`err > 0`)
    /// lane feeds a discontinuous/compare/bit-cast/index op, or any live value/error is non-finite.
    pub fn eval_vertex_with_err(
        &self,
        inputs: &[[u32; 4]; MAX_INPUTS],
        sv_vertex_id: u32,
        sv_instance_id: u32,
        read_cb: impl Fn(usize, usize) -> [u32; 4],
    ) -> Option<([f32; 4], [f64; 4])> {
        const EPS: f64 = f32::EPSILON as f64;
        const MIN_NORM: f64 = f32::MIN_POSITIVE as f64;
        #[inline]
        fn sub_pad(mag: f64) -> f64 {
            if mag > 0.0 && mag < MIN_NORM {
                4.0 * MIN_NORM
            } else {
                0.0
            }
        }

        let mut regs = [[0u32; 4]; MAX_TEMPS];
        let mut reg_err = [[0.0f64; 4]; MAX_TEMPS];
        let mut pos_out = [0u32; 4];
        let mut pos_err = [0.0f64; 4];
        let mut v_regs = *inputs;
        if let Some((reg_idx, lane)) = self.sv_vertex_id {
            v_regs[reg_idx as usize][lane as usize] = sv_vertex_id;
        }
        if let Some((reg_idx, lane)) = self.sv_instance_id {
            v_regs[reg_idx as usize][lane as usize] = sv_instance_id;
        }

        let eval_rel = |rel: RelIndex,
                        regs: &[[u32; 4]; MAX_TEMPS],
                        reg_err: &[[f64; 4]; MAX_TEMPS]|
         -> Option<u32> {
            match rel {
                RelIndex::Temp(idx, lane) => {
                    if reg_err[idx as usize][lane as usize] > 0.0 {
                        return None;
                    }
                    Some(regs[idx as usize][lane as usize])
                }
                RelIndex::Input(idx, lane) => Some(v_regs[idx as usize][lane as usize]),
            }
        };

        let read_raw = |s: Src,
                        regs: &[[u32; 4]; MAX_TEMPS],
                        reg_err: &[[f64; 4]; MAX_TEMPS]|
         -> Option<([u32; 4], [f64; 4])> {
            let (base, base_err) = match s.kind {
                SrcKind::Temp(idx) => (regs[idx as usize], reg_err[idx as usize]),
                SrcKind::Input(idx) => (v_regs[idx as usize], [0.0; 4]),
                SrcKind::Imm(v) => (v, [0.0; 4]),
                SrcKind::Icb { imm, rel } => {
                    let idx = match rel {
                        Some(r) => imm.wrapping_add(eval_rel(r, regs, reg_err)?),
                        None => imm,
                    };
                    // Reject dynamic ICB OOB (avoids backend-dependent OOB vs clamp semantics).
                    (*self.icb.get(idx as usize)?, [0.0; 4])
                }
                SrcKind::Cb { slot, imm, rel } => {
                    let row = match rel {
                        Some(r) => imm.wrapping_add(eval_rel(r, regs, reg_err)?),
                        None => imm,
                    };
                    // Reject relative CB OOB past declared size (root-model `checked_cb` clamps
                    // to `len - 1` when record size exceeds `len`, diverging from zero-fill; 880 N1).
                    if row >= self.cb_decl_size[slot as usize] {
                        return None;
                    }
                    (read_cb(slot as usize, row as usize), [0.0; 4])
                }
            };
            Some((
                [
                    base[s.swizzle[0] as usize],
                    base[s.swizzle[1] as usize],
                    base[s.swizzle[2] as usize],
                    base[s.swizzle[3] as usize],
                ],
                [
                    base_err[s.swizzle[0] as usize],
                    base_err[s.swizzle[1] as usize],
                    base_err[s.swizzle[2] as usize],
                    base_err[s.swizzle[3] as usize],
                ],
            ))
        };

        let read_f = |s: Src,
                      regs: &[[u32; 4]; MAX_TEMPS],
                      reg_err: &[[f64; 4]; MAX_TEMPS]|
         -> Option<([f32; 4], [f64; 4])> {
            let (raw, err) = read_raw(s, regs, reg_err)?;
            Some((
                std::array::from_fn(|i| apply_fmod(f32::from_bits(raw[i]), s.modifier)),
                err,
            ))
        };

        let read_u_exact = |s: Src,
                            mask: u8,
                            regs: &[[u32; 4]; MAX_TEMPS],
                            reg_err: &[[f64; 4]; MAX_TEMPS]|
         -> Option<[u32; 4]> {
            let (raw, err) = read_raw(s, regs, reg_err)?;
            for (i, &e) in err.iter().enumerate() {
                if (mask & (1 << i)) != 0 && e > 0.0 {
                    return None;
                }
            }
            Some(std::array::from_fn(|i| apply_imod(raw[i], s.modifier)))
        };

        for ins in &self.ops {
            let mut r0 = [0u32; 4];
            let mut r1 = [0u32; 4];
            let mut e0 = [0.0f64; 4];
            let e1 = [0.0f64; 4];
            let mut float_out = false;
            let write_mask = dst_write_mask(ins.dst0) | dst_write_mask(ins.dst1);
            let s0 = ins.srcs[0];
            let s1 = ins.srcs[1];
            let s2 = ins.srcs[2];
            let s3 = ins.srcs[3];

            match ins.op {
                OpCode::Mov => {
                    if s0.modifier == 0 && !ins.saturate {
                        let (raw, err) = read_raw(s0, &regs, &reg_err)?;
                        r0 = raw;
                        e0 = err;
                    } else {
                        let (a, err) = read_f(s0, &regs, &reg_err)?;
                        r0 = a.map(f32::to_bits);
                        e0 = err;
                        float_out = true;
                    }
                }
                OpCode::Movc => {
                    // `analyze_vs` rejects `s0.modifier != 0`; condition is raw non-zero bits.
                    // Any inexact float in the condition lane can flip the branch on GPU -> reject.
                    let (c, c_err) = read_raw(s0, &regs, &reg_err)?;
                    for (i, &ce) in c_err.iter().enumerate() {
                        if (write_mask & (1 << i)) != 0 && ce > 0.0 {
                            return None;
                        }
                    }
                    if s1.modifier == 0 && s2.modifier == 0 && !ins.saturate {
                        let (a, a_err) = read_raw(s1, &regs, &reg_err)?;
                        let (b, b_err) = read_raw(s2, &regs, &reg_err)?;
                        for i in 0..4 {
                            if c[i] != 0 {
                                r0[i] = a[i];
                                e0[i] = a_err[i];
                            } else {
                                r0[i] = b[i];
                                e0[i] = b_err[i];
                            }
                        }
                    } else {
                        let (a, a_err) = read_f(s1, &regs, &reg_err)?;
                        let (b, b_err) = read_f(s2, &regs, &reg_err)?;
                        for i in 0..4 {
                            if c[i] != 0 {
                                r0[i] = a[i].to_bits();
                                e0[i] = a_err[i];
                            } else {
                                r0[i] = b[i].to_bits();
                                e0[i] = b_err[i];
                            }
                        }
                        float_out = true;
                    }
                }
                OpCode::Add => {
                    let ((a, ea), (b, eb)) =
                        (read_f(s0, &regs, &reg_err)?, read_f(s1, &regs, &reg_err)?);
                    for i in 0..4 {
                        if (write_mask & (1 << i)) == 0 {
                            continue;
                        }
                        let res = a[i] + b[i];
                        let mag =
                            f64::from(a[i]).abs() + f64::from(b[i]).abs() + f64::from(res).abs();
                        let err = ea[i] + eb[i] + 4.0 * EPS * mag + sub_pad(mag);
                        if !res.is_finite() || !err.is_finite() {
                            return None;
                        }
                        r0[i] = res.to_bits();
                        e0[i] = err;
                    }
                    float_out = true;
                }
                OpCode::Mul => {
                    let ((a, ea), (b, eb)) =
                        (read_f(s0, &regs, &reg_err)?, read_f(s1, &regs, &reg_err)?);
                    for i in 0..4 {
                        if (write_mask & (1 << i)) == 0 {
                            continue;
                        }
                        let res = a[i] * b[i];
                        let aa = f64::from(a[i]).abs();
                        let bb = f64::from(b[i]).abs();
                        let p = aa * bb;
                        let mag = p + f64::from(res).abs();
                        let err = aa * eb[i]
                            + bb * ea[i]
                            + ea[i] * eb[i]
                            + 4.0 * EPS * mag
                            + sub_pad(mag);
                        if !res.is_finite() || !err.is_finite() {
                            return None;
                        }
                        r0[i] = res.to_bits();
                        e0[i] = err;
                    }
                    float_out = true;
                }
                OpCode::Mad => {
                    let ((a, ea), (b, eb), (c, ec)) = (
                        read_f(s0, &regs, &reg_err)?,
                        read_f(s1, &regs, &reg_err)?,
                        read_f(s2, &regs, &reg_err)?,
                    );
                    for i in 0..4 {
                        if (write_mask & (1 << i)) == 0 {
                            continue;
                        }
                        let res = a[i].mul_add(b[i], c[i]);
                        let aa = f64::from(a[i]).abs();
                        let bb = f64::from(b[i]).abs();
                        let cc = f64::from(c[i]).abs();
                        let p = aa * bb;
                        let p_err = aa * eb[i] + bb * ea[i] + ea[i] * eb[i];
                        let mag = p + cc + f64::from(res).abs();
                        let err = p_err + ec[i] + 8.0 * EPS * mag + sub_pad(mag);
                        if !res.is_finite() || !err.is_finite() {
                            return None;
                        }
                        r0[i] = res.to_bits();
                        e0[i] = err;
                    }
                    float_out = true;
                }
                OpCode::Div => {
                    let ((a, ea), (b, eb)) =
                        (read_f(s0, &regs, &reg_err)?, read_f(s1, &regs, &reg_err)?);
                    for i in 0..4 {
                        if (write_mask & (1 << i)) == 0 {
                            continue;
                        }
                        let bv = f64::from(b[i]).abs();
                        if !b[i].is_finite() || bv == 0.0 || bv <= 2.0 * eb[i] {
                            return None;
                        }
                        let res = a[i] / b[i];
                        let ra = f64::from(res).abs();
                        let b_min = bv - eb[i];
                        let err = (ea[i] + ra * eb[i]) / b_min + 8.0 * EPS * ra + sub_pad(ra);
                        if !res.is_finite() || !err.is_finite() {
                            return None;
                        }
                        r0[i] = res.to_bits();
                        e0[i] = err;
                    }
                    float_out = true;
                }
                OpCode::Rcp => {
                    let (a, ea) = read_f(s0, &regs, &reg_err)?;
                    for i in 0..4 {
                        if (write_mask & (1 << i)) == 0 {
                            continue;
                        }
                        let av = f64::from(a[i]).abs();
                        if !a[i].is_finite() || av == 0.0 || av <= 2.0 * ea[i] {
                            return None;
                        }
                        let res = 1.0 / a[i];
                        let ra = f64::from(res).abs();
                        let a_min = av - ea[i];
                        let err = (ra * ea[i]) / a_min + 8.0 * EPS * ra + sub_pad(ra);
                        if !res.is_finite() || !err.is_finite() {
                            return None;
                        }
                        r0[i] = res.to_bits();
                        e0[i] = err;
                    }
                    float_out = true;
                }
                OpCode::Dp2 | OpCode::Dp3 | OpCode::Dp4 => {
                    let ((a, ea), (b, eb)) =
                        (read_f(s0, &regs, &reg_err)?, read_f(s1, &regs, &reg_err)?);
                    let n = match ins.op {
                        OpCode::Dp2 => 2,
                        OpCode::Dp3 => 3,
                        _ => 4,
                    };
                    let mut sum = 0.0f32;
                    let mut prod_sum = 0.0f64;
                    let mut prop_err = 0.0f64;
                    for i in 0..n {
                        sum += a[i] * b[i];
                        let aa = f64::from(a[i]).abs();
                        let bb = f64::from(b[i]).abs();
                        prod_sum += aa * bb;
                        prop_err += aa * eb[i] + bb * ea[i] + ea[i] * eb[i];
                    }
                    // Metal lowers `dot()` to FMA with backend-defined reduction order;
                    // `8 * EPS * sum(|a_i * b_i|)` bounds canceling terms & reassociation
                    // (880 M2, RP2 C1).
                    let mag = prod_sum + f64::from(sum).abs();
                    let err = prop_err + 8.0 * EPS * mag + sub_pad(mag);
                    if !sum.is_finite() || !err.is_finite() {
                        return None;
                    }
                    r0 = [sum.to_bits(); 4];
                    e0 = [err; 4];
                    float_out = true;
                }
                OpCode::Min => {
                    let ((a, ea), (b, eb)) =
                        (read_f(s0, &regs, &reg_err)?, read_f(s1, &regs, &reg_err)?);
                    for i in 0..4 {
                        if (write_mask & (1 << i)) == 0 {
                            continue;
                        }
                        r0[i] = a[i].min(b[i]).to_bits();
                        e0[i] = ea[i].max(eb[i]);
                    }
                    float_out = true;
                }
                OpCode::Max => {
                    let ((a, ea), (b, eb)) =
                        (read_f(s0, &regs, &reg_err)?, read_f(s1, &regs, &reg_err)?);
                    for i in 0..4 {
                        if (write_mask & (1 << i)) == 0 {
                            continue;
                        }
                        r0[i] = a[i].max(b[i]).to_bits();
                        e0[i] = ea[i].max(eb[i]);
                    }
                    float_out = true;
                }
                OpCode::Frc => {
                    // Discontinuous at integers: reject any inexact input lane.
                    // Match Metal `fract(x) = fmin(x - floor(x), 0x1.fffffep-1f)` (MSL §6.2).
                    let (a, ea) = read_f(s0, &regs, &reg_err)?;
                    for i in 0..4 {
                        if (write_mask & (1 << i)) == 0 {
                            continue;
                        }
                        if ea[i] > 0.0 {
                            return None;
                        }
                        let f = a[i] - a[i].floor();
                        let res = if f.is_nan() {
                            f32::NAN
                        } else {
                            f.min(f32::from_bits(0x3F7F_FFFF))
                        };
                        r0[i] = res.to_bits();
                    }
                    float_out = true;
                }
                OpCode::RoundNe | OpCode::RoundNi | OpCode::RoundPi | OpCode::RoundZ => {
                    let (a, ea) = read_f(s0, &regs, &reg_err)?;
                    for i in 0..4 {
                        if (write_mask & (1 << i)) == 0 {
                            continue;
                        }
                        if ea[i] > 0.0 {
                            return None;
                        }
                        let res = match ins.op {
                            OpCode::RoundNe => a[i].round_ties_even(),
                            OpCode::RoundNi => a[i].floor(),
                            OpCode::RoundPi => a[i].ceil(),
                            _ => a[i].trunc(),
                        };
                        r0[i] = res.to_bits();
                    }
                    float_out = true;
                }
                OpCode::Sqrt => {
                    let (a, ea) = read_f(s0, &regs, &reg_err)?;
                    for i in 0..4 {
                        if (write_mask & (1 << i)) == 0 {
                            continue;
                        }
                        let av = f64::from(a[i]);
                        if !a[i].is_finite() || av < 0.0 {
                            return None;
                        }
                        let res = a[i].sqrt();
                        let err = if av == 0.0 && ea[i] == 0.0 {
                            0.0
                        } else if av <= ea[i] {
                            return None;
                        } else {
                            let ra = f64::from(res).abs();
                            ea[i] / (2.0 * (av - ea[i]).sqrt()) + 4.0 * EPS * ra + sub_pad(ra)
                        };
                        if !res.is_finite() || !err.is_finite() {
                            return None;
                        }
                        r0[i] = res.to_bits();
                        e0[i] = err;
                    }
                    float_out = true;
                }
                OpCode::Eq | OpCode::Ne | OpCode::Lt | OpCode::Ge => {
                    let ((a, ea), (b, eb)) =
                        (read_f(s0, &regs, &reg_err)?, read_f(s1, &regs, &reg_err)?);
                    for i in 0..4 {
                        if (write_mask & (1 << i)) == 0 {
                            continue;
                        }
                        if ea[i] > 0.0 || eb[i] > 0.0 {
                            return None;
                        }
                        let cond = match ins.op {
                            OpCode::Eq => a[i] == b[i],
                            OpCode::Ne => a[i] != b[i],
                            OpCode::Lt => a[i] < b[i],
                            _ => a[i] >= b[i],
                        };
                        r0[i] = bool_mask(cond);
                    }
                }
                OpCode::Iadd => {
                    let (a, b) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                    );
                    r0 = std::array::from_fn(|i| a[i].wrapping_add(b[i]));
                }
                OpCode::Ineg => {
                    let a = read_u_exact(s0, write_mask, &regs, &reg_err)?;
                    r0 = std::array::from_fn(|i| a[i].wrapping_neg());
                }
                OpCode::Imul => {
                    let (a, b) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                    );
                    for i in 0..4 {
                        let p = i64::from(a[i] as i32) * i64::from(b[i] as i32);
                        r0[i] = (p >> 32) as u32;
                        r1[i] = p as u32;
                    }
                }
                OpCode::Imad => {
                    let (a, b, c) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                        read_u_exact(s2, write_mask, &regs, &reg_err)?,
                    );
                    r0 = std::array::from_fn(|i| {
                        (a[i] as i32)
                            .wrapping_mul(b[i] as i32)
                            .wrapping_add(c[i] as i32) as u32
                    });
                }
                OpCode::Umul => {
                    let (a, b) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                    );
                    for i in 0..4 {
                        let p = u64::from(a[i]) * u64::from(b[i]);
                        r0[i] = (p >> 32) as u32;
                        r1[i] = p as u32;
                    }
                }
                OpCode::Umad => {
                    let (a, b, c) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                        read_u_exact(s2, write_mask, &regs, &reg_err)?,
                    );
                    r0 = std::array::from_fn(|i| a[i].wrapping_mul(b[i]).wrapping_add(c[i]));
                }
                OpCode::Udiv => {
                    let (a, b) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                    );
                    for i in 0..4 {
                        r0[i] = a[i].checked_div(b[i]).unwrap_or(0xFFFF_FFFF);
                        r1[i] = a[i].checked_rem(b[i]).unwrap_or(0xFFFF_FFFF);
                    }
                }
                OpCode::And => {
                    let (a, b) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                    );
                    r0 = std::array::from_fn(|i| a[i] & b[i]);
                }
                OpCode::Or => {
                    let (a, b) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                    );
                    r0 = std::array::from_fn(|i| a[i] | b[i]);
                }
                OpCode::Xor => {
                    let (a, b) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                    );
                    r0 = std::array::from_fn(|i| a[i] ^ b[i]);
                }
                OpCode::Not => {
                    let a = read_u_exact(s0, write_mask, &regs, &reg_err)?;
                    r0 = std::array::from_fn(|i| !a[i]);
                }
                OpCode::Ishl => {
                    let (a, b) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                    );
                    r0 = std::array::from_fn(|i| a[i].wrapping_shl(b[i] & 31));
                }
                OpCode::Ishr => {
                    let (a, b) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                    );
                    r0 = std::array::from_fn(|i| ((a[i] as i32).wrapping_shr(b[i] & 31)) as u32);
                }
                OpCode::Ushr => {
                    let (a, b) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                    );
                    r0 = std::array::from_fn(|i| a[i].wrapping_shr(b[i] & 31));
                }
                OpCode::Ieq => {
                    let (a, b) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                    );
                    r0 = std::array::from_fn(|i| bool_mask(a[i] == b[i]));
                }
                OpCode::Ine => {
                    let (a, b) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                    );
                    r0 = std::array::from_fn(|i| bool_mask(a[i] != b[i]));
                }
                OpCode::Ilt => {
                    let (a, b) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                    );
                    r0 = std::array::from_fn(|i| bool_mask((a[i] as i32) < (b[i] as i32)));
                }
                OpCode::Ige => {
                    let (a, b) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                    );
                    r0 = std::array::from_fn(|i| bool_mask((a[i] as i32) >= (b[i] as i32)));
                }
                OpCode::Ult => {
                    let (a, b) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                    );
                    r0 = std::array::from_fn(|i| bool_mask(a[i] < b[i]));
                }
                OpCode::Uge => {
                    let (a, b) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                    );
                    r0 = std::array::from_fn(|i| bool_mask(a[i] >= b[i]));
                }
                OpCode::Imin => {
                    let (a, b) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                    );
                    r0 = std::array::from_fn(|i| (a[i] as i32).min(b[i] as i32) as u32);
                }
                OpCode::Imax => {
                    let (a, b) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                    );
                    r0 = std::array::from_fn(|i| (a[i] as i32).max(b[i] as i32) as u32);
                }
                OpCode::Umin => {
                    let (a, b) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                    );
                    r0 = std::array::from_fn(|i| a[i].min(b[i]));
                }
                OpCode::Umax => {
                    let (a, b) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                    );
                    r0 = std::array::from_fn(|i| a[i].max(b[i]));
                }
                OpCode::Ubfe | OpCode::Ibfe => {
                    let (w, o, x) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                        read_u_exact(s2, write_mask, &regs, &reg_err)?,
                    );
                    let signed = ins.op == OpCode::Ibfe;
                    for i in 0..4 {
                        let wi = w[i] & 31;
                        let oi = o[i] & 31;
                        r0[i] = if wi == 0 {
                            0
                        } else if wi + oi < 32 {
                            let shl = x[i].wrapping_shl((32 - wi - oi) & 31);
                            if signed {
                                ((shl as i32).wrapping_shr((32 - wi) & 31)) as u32
                            } else {
                                shl.wrapping_shr((32 - wi) & 31)
                            }
                        } else if signed {
                            ((x[i] as i32).wrapping_shr(oi)) as u32
                        } else {
                            x[i].wrapping_shr(oi)
                        };
                    }
                }
                OpCode::Bfi => {
                    let (w, o, iv, base) = (
                        read_u_exact(s0, write_mask, &regs, &reg_err)?,
                        read_u_exact(s1, write_mask, &regs, &reg_err)?,
                        read_u_exact(s2, write_mask, &regs, &reg_err)?,
                        read_u_exact(s3, write_mask, &regs, &reg_err)?,
                    );
                    for i in 0..4 {
                        let oi = o[i] & 31;
                        let m = ((1u32.wrapping_shl(w[i] & 31)).wrapping_sub(1)).wrapping_shl(oi);
                        r0[i] = (iv[i].wrapping_shl(oi) & m) | (base[i] & !m);
                    }
                }
                OpCode::Itof => {
                    let a = read_u_exact(s0, write_mask, &regs, &reg_err)?;
                    r0 = std::array::from_fn(|i| (a[i] as i32 as f32).to_bits());
                    float_out = true;
                }
                OpCode::Utof => {
                    let a = read_u_exact(s0, write_mask, &regs, &reg_err)?;
                    r0 = std::array::from_fn(|i| (a[i] as f32).to_bits());
                    float_out = true;
                }
                OpCode::Ftoi => {
                    let (a, ea) = read_f(s0, &regs, &reg_err)?;
                    for i in 0..4 {
                        if (write_mask & (1 << i)) == 0 {
                            continue;
                        }
                        if ea[i] > 0.0 {
                            return None;
                        }
                        r0[i] = ftoi_d3d(a[i]) as u32;
                    }
                }
                OpCode::Ftou => {
                    let (a, ea) = read_f(s0, &regs, &reg_err)?;
                    for i in 0..4 {
                        if (write_mask & (1 << i)) == 0 {
                            continue;
                        }
                        if ea[i] > 0.0 {
                            return None;
                        }
                        r0[i] = ftou_d3d(a[i]);
                    }
                }
            }

            if ins.saturate && float_out {
                for (i, lane) in r0.iter_mut().enumerate() {
                    if (write_mask & (1 << i)) == 0 {
                        continue;
                    }
                    let x = f32::from_bits(*lane);
                    if !x.is_finite() && e0[i] > 0.0 {
                        return None;
                    }
                    let s = if x.is_nan() { 0.0 } else { x.clamp(0.0, 1.0) };
                    *lane = s.to_bits();
                }
            }

            write_dst(
                ins.dst0,
                r0,
                e0,
                &mut regs,
                &mut reg_err,
                &mut pos_out,
                &mut pos_err,
            );
            write_dst(
                ins.dst1,
                r1,
                e1,
                &mut regs,
                &mut reg_err,
                &mut pos_out,
                &mut pos_err,
            );
        }

        let _ = self.temp_count;
        let out = pos_out.map(f32::from_bits);
        if out.iter().all(|v| v.is_finite()) && pos_err.iter().all(|e| e.is_finite()) {
            Some((out, pos_err))
        } else {
            None
        }
    }
}

#[inline]
fn bool_mask(v: bool) -> u32 {
    if v { 0xFFFF_FFFF } else { 0 }
}

#[inline]
fn apply_fmod(x: f32, modifier: u8) -> f32 {
    match modifier {
        0 => x,
        1 => -x,
        2 => x.abs(),
        3 => -x.abs(),
        _ => x,
    }
}

#[inline]
fn apply_imod(x: u32, modifier: u8) -> u32 {
    match modifier {
        0 => x,
        1 => x.wrapping_neg(),
        2 => (x as i32).wrapping_abs() as u32,
        3 => (x as i32).wrapping_abs().wrapping_neg() as u32,
        _ => x,
    }
}

#[inline]
fn ftoi_d3d(x: f32) -> i32 {
    if x.is_nan() {
        0
    } else if x >= 2147483648.0 {
        i32::MAX
    } else if x <= -2147483648.0 {
        i32::MIN
    } else {
        x as i32
    }
}

#[inline]
fn ftou_d3d(x: f32) -> u32 {
    if x.is_nan() || x <= 0.0 {
        0
    } else if x >= 4294967296.0 {
        u32::MAX
    } else {
        x as u32
    }
}

#[inline]
fn dst_write_mask(dst: Dst) -> u8 {
    match dst {
        Dst::Null => 0,
        Dst::Temp(_, mask) | Dst::PosOut(mask) => mask,
    }
}

#[inline]
fn write_dst(
    dst: Dst,
    val: [u32; 4],
    err: [f64; 4],
    regs: &mut [[u32; 4]; MAX_TEMPS],
    reg_err: &mut [[f64; 4]; MAX_TEMPS],
    pos_out: &mut [u32; 4],
    pos_err: &mut [f64; 4],
) {
    let (target, target_err, mask) = match dst {
        Dst::Null => return,
        Dst::Temp(idx, mask) => (&mut regs[idx as usize], &mut reg_err[idx as usize], mask),
        Dst::PosOut(mask) => (pos_out, pos_err, mask),
    };
    for i in 0..4 {
        if mask & (1 << i) != 0 {
            target[i] = val[i];
            target_err[i] = err[i];
        }
    }
}

/// Analyze raw DXBC container bytes for G-COVER metadata.
pub fn analyze(dxbc: &[u8]) -> ShaderCover {
    let Ok(container) = Container::parse(dxbc) else {
        return ShaderCover::Other;
    };
    let Some(prog_bytes) = container.program() else {
        return ShaderCover::Other;
    };
    let Some(hdr) = program_header(prog_bytes) else {
        return ShaderCover::Other;
    };
    match hdr.kind {
        ShaderKind::Pixel => ShaderCover::Pixel(analyze_ps(&container, prog_bytes)),
        ShaderKind::Vertex => ShaderCover::Vertex(analyze_vs(&container, prog_bytes, hdr)),
        _ => ShaderCover::Other,
    }
}

fn analyze_ps(container: &Container<'_>, prog_bytes: &[u8]) -> PsCover {
    let Ok(outs) = container.output_signature() else {
        return PsCover::CONSERVATIVE;
    };
    let Ok(insns) = program::decode(prog_bytes) else {
        return PsCover::CONSERVATIVE;
    };
    let mut has_discard = false;
    let mut writes_coverage = false;
    let mut writes_depth = false;

    for e in &outs {
        if e.system_value == 66 || e.semantic.eq_ignore_ascii_case("sv_coverage") {
            writes_coverage = true;
        }
        if matches!(e.system_value, 65 | 67 | 68 | 69)
            || e.semantic.eq_ignore_ascii_case("sv_depth")
            || e.semantic.eq_ignore_ascii_case("sv_depthgreaterequal")
            || e.semantic.eq_ignore_ascii_case("sv_depthlessequal")
            || e.semantic.eq_ignore_ascii_case("sv_stencilref")
        {
            writes_depth = true;
        }
    }

    for ins in &insns {
        if ins.op.name == "discard" {
            has_discard = true;
        }
        for op in &ins.operands {
            match op.ty {
                reg::OUTPUT_COVERAGE_MASK => writes_coverage = true,
                reg::OUTPUT_DEPTH
                | reg::OUTPUT_DEPTH_GREATER_EQUAL
                | reg::OUTPUT_DEPTH_LESS_EQUAL
                | reg::OUTPUT_STENCIL_REF => writes_depth = true,
                _ => {}
            }
        }
    }

    PsCover {
        has_discard,
        writes_coverage,
        writes_depth,
    }
}

fn is_control_flow(name: &str) -> bool {
    matches!(
        name,
        "if" | "else"
            | "endif"
            | "loop"
            | "endloop"
            | "switch"
            | "case"
            | "default"
            | "endswitch"
            | "break"
            | "breakc"
            | "continue"
            | "continuec"
            | "call"
            | "callc"
            | "retc"
            | "interface_call"
            | "label"
    )
}

fn decode_opcode(name: &str) -> Option<OpCode> {
    Some(match name {
        "mov" => OpCode::Mov,
        "movc" => OpCode::Movc,
        "add" => OpCode::Add,
        "mul" => OpCode::Mul,
        "mad" => OpCode::Mad,
        "div" => OpCode::Div,
        "rcp" => OpCode::Rcp,
        "dp2" => OpCode::Dp2,
        "dp3" => OpCode::Dp3,
        "dp4" => OpCode::Dp4,
        "min" => OpCode::Min,
        "max" => OpCode::Max,
        "frc" => OpCode::Frc,
        "round_ne" => OpCode::RoundNe,
        "round_ni" => OpCode::RoundNi,
        "round_pi" => OpCode::RoundPi,
        "round_z" => OpCode::RoundZ,
        "sqrt" => OpCode::Sqrt,
        // `rsq` -> Metal `rsqrt()` permits up to 4 ULP divergence even without fast-math (RP2 C1).
        "eq" => OpCode::Eq,
        "ne" => OpCode::Ne,
        "lt" => OpCode::Lt,
        "ge" => OpCode::Ge,
        "iadd" => OpCode::Iadd,
        "ineg" => OpCode::Ineg,
        "imul" => OpCode::Imul,
        "imad" => OpCode::Imad,
        "umul" => OpCode::Umul,
        "umad" => OpCode::Umad,
        "udiv" => OpCode::Udiv,
        "and" => OpCode::And,
        "or" => OpCode::Or,
        "xor" => OpCode::Xor,
        "not" => OpCode::Not,
        "ishl" => OpCode::Ishl,
        "ishr" => OpCode::Ishr,
        "ushr" => OpCode::Ushr,
        "ieq" => OpCode::Ieq,
        "ine" => OpCode::Ine,
        "ilt" => OpCode::Ilt,
        "ige" => OpCode::Ige,
        "ult" => OpCode::Ult,
        "uge" => OpCode::Uge,
        "imin" => OpCode::Imin,
        "imax" => OpCode::Imax,
        "umin" => OpCode::Umin,
        "umax" => OpCode::Umax,
        "ubfe" => OpCode::Ubfe,
        "ibfe" => OpCode::Ibfe,
        "bfi" => OpCode::Bfi,
        "itof" => OpCode::Itof,
        "utof" => OpCode::Utof,
        "ftoi" => OpCode::Ftoi,
        "ftou" => OpCode::Ftou,
        _ => return None,
    })
}

fn is_clip_or_cull(e: &SigElement) -> bool {
    e.system_value == 2
        || e.system_value == 3
        || e.semantic
            .to_ascii_lowercase()
            .starts_with("sv_clipdistance")
        || e.semantic
            .to_ascii_lowercase()
            .starts_with("sv_culldistance")
}

fn is_layer_or_viewport(e: &SigElement) -> bool {
    e.system_value == 4
        || e.system_value == 5
        || e.semantic.eq_ignore_ascii_case("sv_rendertargetarrayindex")
        || e.semantic.eq_ignore_ascii_case("sv_viewportarrayindex")
}

fn dst_mask(op: &Operand) -> Option<u8> {
    // Match `msl/mod.rs:644-647`: any non-`Select::Mask` destination writes `.xyzw` (`0xf`).
    // Accept only explicit non-empty `Select::Mask` so 1-component `Select::None` is rejected
    // rather than modeled as `.x`-only (RP2 C2).
    match op.select {
        Select::Mask(m) if (m & 0xf) != 0 => Some(m & 0xf),
        _ => None,
    }
}

fn src_swizzle(op: &Operand) -> Option<[u8; 4]> {
    if op.ty == reg::IMMEDIATE32 {
        return match op.imm.len() {
            1 => match op.select {
                Select::None | Select::Mask(0) | Select::Select1(0) => Some([0, 0, 0, 0]),
                _ => None,
            },
            4 => match op.select {
                Select::Swizzle(s) => Some(s),
                Select::Select1(l) if l < 4 => Some([l; 4]),
                Select::None | Select::Mask(0) => Some([0, 1, 2, 3]),
                _ => None,
            },
            _ => None,
        };
    }
    // Match `msl/mod.rs:616-622`: `Select::None` on non-`IMMEDIATE32` registers emits `.xyzw`,
    // not `.xxxx`; reject it rather than assuming `.xxxx` (RP2 C2).
    match op.select {
        Select::Swizzle(s) => Some(s),
        Select::Select1(l) if l < 4 => Some([l; 4]),
        _ => None,
    }
}

fn modifier_allowed(op: OpCode, src_idx: usize, modifier: u8) -> bool {
    if modifier == 0 {
        return true;
    }
    if modifier > 3 {
        return false;
    }
    match op {
        // Float ops accept neg (1), abs (2), -abs (3) on all sources.
        OpCode::Mov
        | OpCode::Add
        | OpCode::Mul
        | OpCode::Mad
        | OpCode::Div
        | OpCode::Rcp
        | OpCode::Dp2
        | OpCode::Dp3
        | OpCode::Dp4
        | OpCode::Min
        | OpCode::Max
        | OpCode::Frc
        | OpCode::RoundNe
        | OpCode::RoundNi
        | OpCode::RoundPi
        | OpCode::RoundZ
        | OpCode::Sqrt
        | OpCode::Eq
        | OpCode::Ne
        | OpCode::Lt
        | OpCode::Ge
        | OpCode::Ftoi
        | OpCode::Ftou => true,
        // `movc` condition (`src_idx == 0`) uses unsigned/raw semantics in `msl/mod.rs:766`;
        // reject modifiers on src0, allow float modifiers on value arms src1/src2.
        OpCode::Movc => src_idx != 0,
        // Integer arithmetic/compare ops: only neg (1) is identical in Ty::I and Ty::U;
        // reject abs/-abs (2, 3) which diverge on Ty::U in `msl/mod.rs`.
        OpCode::Iadd
        | OpCode::Ineg
        | OpCode::Imul
        | OpCode::Imad
        | OpCode::Umul
        | OpCode::Umad
        | OpCode::Udiv
        | OpCode::Ieq
        | OpCode::Ine
        | OpCode::Ilt
        | OpCode::Ige
        | OpCode::Ult
        | OpCode::Uge
        | OpCode::Imin
        | OpCode::Imax
        | OpCode::Umin
        | OpCode::Umax
        | OpCode::Itof
        | OpCode::Utof => modifier == 1,
        // Bitwise / shift / bitfield ops: disallow all source modifiers.
        OpCode::And
        | OpCode::Or
        | OpCode::Xor
        | OpCode::Not
        | OpCode::Ishl
        | OpCode::Ishr
        | OpCode::Ushr
        | OpCode::Ubfe
        | OpCode::Ibfe
        | OpCode::Bfi => false,
    }
}

fn compile_rel(op: &Operand) -> Option<RelIndex> {
    if op.modifier != 0 || op.indices.len() != 1 || op.indices[0].rel.is_some() {
        return None;
    }
    let idx = usize::try_from(op.indices[0].imm).ok()?;
    let lane = match op.select {
        Select::Select1(l) if l < 4 => l,
        Select::Swizzle([l, ..]) if l < 4 => l,
        Select::None if op.components == 1 => 0,
        _ => return None,
    };
    match op.ty {
        reg::TEMP if idx < MAX_TEMPS => Some(RelIndex::Temp(idx as u8, lane)),
        reg::INPUT if idx < MAX_INPUTS => Some(RelIndex::Input(idx as u8, lane)),
        _ => None,
    }
}

fn compile_src(op: &Operand) -> Option<Src> {
    if op.modifier > 3 {
        return None;
    }
    let swizzle = src_swizzle(op)?;
    let kind = match op.ty {
        reg::TEMP => {
            if op.indices.len() != 1 || op.indices[0].rel.is_some() {
                return None;
            }
            let idx = usize::try_from(op.indices[0].imm).ok()?;
            if idx >= MAX_TEMPS {
                return None;
            }
            SrcKind::Temp(idx as u8)
        }
        reg::INPUT => {
            if op.indices.len() != 1 || op.indices[0].rel.is_some() {
                return None;
            }
            let idx = usize::try_from(op.indices[0].imm).ok()?;
            if idx >= MAX_INPUTS {
                return None;
            }
            SrcKind::Input(idx as u8)
        }
        reg::IMMEDIATE32 => {
            if !op.indices.is_empty() {
                return None;
            }
            let v = match op.imm.as_slice() {
                [x] => [*x; 4],
                [x, y, z, w] => [*x, *y, *z, *w],
                _ => return None,
            };
            SrcKind::Imm(v)
        }
        reg::IMMEDIATE_CONSTANT_BUFFER => {
            if op.indices.len() != 1 {
                return None;
            }
            let imm = u32::try_from(op.indices[0].imm).ok()?;
            let rel = match &op.indices[0].rel {
                Some(r) => Some(compile_rel(r)?),
                None => None,
            };
            SrcKind::Icb { imm, rel }
        }
        reg::CONSTANT_BUFFER => {
            // SM4/SM5.0 2D cb#[slot][row]; reject SM5.1 3D or dynamic slot indexing.
            if op.indices.len() != 2 || op.indices[0].rel.is_some() {
                return None;
            }
            let slot = usize::try_from(op.indices[0].imm).ok()?;
            if slot >= MAX_CB_SLOTS {
                return None;
            }
            let imm = u32::try_from(op.indices[1].imm).ok()?;
            let rel = match &op.indices[1].rel {
                Some(r) => Some(compile_rel(r)?),
                None => None,
            };
            SrcKind::Cb {
                slot: slot as u8,
                imm,
                rel,
            }
        }
        _ => return None,
    };
    Some(Src {
        kind,
        swizzle,
        modifier: op.modifier,
    })
}

fn analyze_vs(container: &Container<'_>, prog_bytes: &[u8], hdr: crate::ProgramHeader) -> VsCover {
    if hdr.major > 5 || (hdr.major == 5 && hdr.minor >= 1) {
        return VsCover::Unprovable(VsReject::Sm51);
    }
    let Ok(ins_sig) = container.input_signature() else {
        return VsCover::Unprovable(VsReject::Malformed);
    };
    let Ok(out_sig) = container.output_signature() else {
        return VsCover::Unprovable(VsReject::Malformed);
    };
    let Ok(insns) = program::decode(prog_bytes) else {
        return VsCover::Unprovable(VsReject::Malformed);
    };

    let mut pos_reg: Option<u32> = None;
    for e in &out_sig {
        if is_clip_or_cull(e) {
            return VsCover::Unprovable(VsReject::HasClipOrCull);
        }
        if is_layer_or_viewport(e) {
            return VsCover::Unprovable(VsReject::WritesLayerOrViewport);
        }
        // Match `msl/io.rs`: VS system values match strictly on `system_value`, and reject
        // ambiguous `system_value == 0` outputs with an `SV_*` semantic name.
        if e.system_value == 1 {
            if pos_reg.is_some() || e.register >= 32 || (e.mask & 0xf) != 0xf {
                return VsCover::Unprovable(VsReject::NoPosition);
            }
            pos_reg = Some(e.register);
        } else if e.system_value == 0 && e.semantic.to_ascii_lowercase().starts_with("sv_") {
            return VsCover::Unprovable(VsReject::NoPosition);
        }
    }
    let Some(pos_reg) = pos_reg else {
        return VsCover::Unprovable(VsReject::NoPosition);
    };

    let mut sv_vertex_id: Option<(u8, u8)> = None;
    let mut sv_instance_id: Option<(u8, u8)> = None;
    let mut user_input_mask = [0u8; MAX_INPUTS];
    let mut user_elem_count = [0u8; MAX_INPUTS];
    for e in &ins_sig {
        if e.register >= MAX_INPUTS as u32 {
            return VsCover::Unprovable(VsReject::UnsupportedInput);
        }
        let r = e.register as usize;
        if e.system_value == 6 {
            let m = e.mask & 0xf;
            if m.count_ones() != 1 || sv_vertex_id.is_some() {
                return VsCover::Unprovable(VsReject::UnsupportedInput);
            }
            sv_vertex_id = Some((e.register as u8, m.trailing_zeros() as u8));
        } else if e.system_value == 8 {
            let m = e.mask & 0xf;
            if m.count_ones() != 1 || sv_instance_id.is_some() {
                return VsCover::Unprovable(VsReject::UnsupportedInput);
            }
            sv_instance_id = Some((e.register as u8, m.trailing_zeros() as u8));
        } else if e.system_value != 0 {
            return VsCover::Unprovable(VsReject::UnsupportedInput);
        } else {
            // `msl/io.rs` treats `system_value == 0` as a user vertex attribute even if the
            // semantic text says `SV_*`; reject ambiguous `SV_*` with `system_value == 0`.
            if e.semantic.to_ascii_lowercase().starts_with("sv_") {
                return VsCover::Unprovable(VsReject::UnsupportedInput);
            }
            user_input_mask[r] |= e.mask & 0xf;
            user_elem_count[r] = user_elem_count[r].saturating_add(1);
        }
    }
    // Reject overlapping system-value / user input lanes: `msl/io.rs` copies ISGN entries
    // in declaration order (later entry wins), so overlap diverges from fixed-order loading (RP2 M1).
    if (sv_vertex_id.is_some() && sv_vertex_id == sv_instance_id)
        || sv_vertex_id.is_some_and(|(r, l)| (user_input_mask[r as usize] & (1 << l)) != 0)
        || sv_instance_id.is_some_and(|(r, l)| (user_input_mask[r as usize] & (1 << l)) != 0)
    {
        return VsCover::Unprovable(VsReject::UnsupportedInput);
    }

    let mut temp_count = 0usize;
    let mut icb: Vec<[u32; 4]> = Vec::new();
    let mut cb_decl_size = [0u32; MAX_CB_SLOTS];
    let mut exec_insns: Vec<&Instruction> = Vec::new();
    let mut seen_ret = false;

    for ins in &insns {
        let name = ins.op.name;
        if is_control_flow(name) {
            return VsCover::Unprovable(VsReject::ControlFlow);
        }
        if name == "dcl_temps" {
            let n = ins.raw.first().copied().unwrap_or(0) as usize;
            if n > MAX_TEMPS {
                return VsCover::Unprovable(VsReject::TooManyTemps);
            }
            temp_count = temp_count.max(n);
            continue;
        }
        if name == "dcl_constant_buffer" {
            if let Some(op) = ins.operands.first()
                && op.ty == reg::CONSTANT_BUFFER
                && let Some(slot_idx) = op.indices.first()
                && slot_idx.rel.is_none()
                && let Ok(slot) = usize::try_from(slot_idx.imm)
                && slot < MAX_CB_SLOTS
            {
                let size = match op.indices.get(1) {
                    Some(x) if x.rel.is_none() => {
                        let s = x.imm.min(1 << 20) as u32;
                        if s > 4096 {
                            return VsCover::Unprovable(VsReject::UnsupportedOperand);
                        }
                        s
                    }
                    _ => 4096,
                };
                cb_decl_size[slot] = size;
            }
            continue;
        }
        if name == "dcl_output_siv" || name == "dcl_output_sgv" {
            // Check raw D3D_NAME system value word for clip/cull/layer/viewport.
            if let Some(&sv) = ins.raw.first() {
                if sv == 2 || sv == 3 {
                    return VsCover::Unprovable(VsReject::HasClipOrCull);
                }
                if sv == 4 || sv == 5 {
                    return VsCover::Unprovable(VsReject::WritesLayerOrViewport);
                }
            }
            continue;
        }
        if name == "customdata" {
            if ins.controls == 3 {
                let (rows, rem) = ins.raw.as_chunks::<4>();
                if !rem.is_empty() {
                    return VsCover::Unprovable(VsReject::Malformed);
                }
                if rows.len() > MAX_ICB_ROWS || !icb.is_empty() {
                    return VsCover::Unprovable(VsReject::TooComplex);
                }
                icb = rows.to_vec();
            }
            continue;
        }
        if name.starts_with("dcl_") || name == "nop" {
            continue;
        }
        if name == "ret" {
            seen_ret = true;
            continue;
        }
        if seen_ret {
            // Non-trivial instructions after `ret` (e.g., subroutine bodies) -> reject.
            return VsCover::Unprovable(VsReject::ControlFlow);
        }
        exec_insns.push(ins);
    }

    // Backward dependency slice from o[pos_reg].xyzw.
    let mut live_out = 0xfu8;
    let mut live_temp = [0u8; MAX_TEMPS];
    let mut used_inputs = 0u32;
    let mut used_cbs = 0u16;
    let mut cb_max_row = [0u32; MAX_CB_SLOTS];
    let mut uses_vertex_id = false;
    let mut uses_instance_id = false;
    let mut slice: Vec<SliceOp> = Vec::new();

    for ins in exec_insns.into_iter().rev() {
        let ndst = ins.op.dst as usize;
        let nsrc = ins.op.src as usize;
        if ins.operands.len() != ndst + nsrc || ndst == 0 || ndst > 2 || nsrc > 4 {
            // Instructions without destinations (if any slip past decl/control-flow) are
            // skipped unless they could write position (none do without dst).
            if ndst == 0 {
                continue;
            }
            return VsCover::Unprovable(VsReject::UnsupportedOp);
        }

        // Reject any dynamic, 0-dim, non-Mask, or out-of-range destination write to TEMP
        // or OUTPUT immediately so we can never silently skip an overwrite of o[pos_reg]
        // or a live temp (`msl/mod.rs:473,644` treats 0-dim as reg 0 and non-Mask as 0xf).
        for op in &ins.operands[..ndst] {
            if matches!(op.ty, reg::TEMP | reg::OUTPUT)
                && (dst_mask(op).is_none()
                    || op.indices.len() != 1
                    || op.indices[0].rel.is_some()
                    || usize::try_from(op.indices[0].imm).is_err()
                    || (op.ty == reg::TEMP && op.indices[0].imm >= MAX_TEMPS as u64))
            {
                return VsCover::Unprovable(VsReject::UnsupportedOperand);
            }
        }

        // Check whether any destination writes a currently-live channel.
        let mut eff_dst_mask = 0u8;
        let mut dsts = [Dst::Null; 2];
        for (d_i, op) in ins.operands[..ndst].iter().enumerate() {
            if op.ty == reg::NULL {
                dsts[d_i] = Dst::Null;
                continue;
            }
            let Some(m) = dst_mask(op) else {
                continue;
            };
            if op.indices.len() != 1 || op.indices[0].rel.is_some() {
                continue;
            }
            let Ok(idx) = usize::try_from(op.indices[0].imm) else {
                continue;
            };
            match op.ty {
                reg::OUTPUT if idx == pos_reg as usize => {
                    eff_dst_mask |= m & live_out;
                    dsts[d_i] = Dst::PosOut(m);
                }
                reg::TEMP if idx < MAX_TEMPS => {
                    eff_dst_mask |= m & live_temp[idx];
                    dsts[d_i] = Dst::Temp(idx as u8, m);
                }
                _ => {
                    // Writing to another output o# != pos_reg is irrelevant to SV_Position.
                    dsts[d_i] = Dst::Null;
                }
            }
        }

        if eff_dst_mask == 0 {
            continue;
        }

        // This instruction feeds SV_Position: validate opcode and every destination/source.
        let Some(opcode) = decode_opcode(ins.op.name) else {
            return VsCover::Unprovable(VsReject::UnsupportedOp);
        };
        for op in &ins.operands[..ndst] {
            match op.ty {
                reg::NULL => {}
                reg::OUTPUT => {
                    if op.indices.len() != 1 || op.indices[0].rel.is_some() {
                        return VsCover::Unprovable(VsReject::UnsupportedOperand);
                    }
                }
                reg::TEMP => {
                    if op.indices.len() != 1
                        || op.indices[0].rel.is_some()
                        || op.indices[0].imm >= MAX_TEMPS as u64
                    {
                        return VsCover::Unprovable(VsReject::UnsupportedOperand);
                    }
                    temp_count = temp_count.max(op.indices[0].imm as usize + 1);
                }
                _ => return VsCover::Unprovable(VsReject::UnsupportedOperand),
            }
        }

        // Clear killed destination lanes before marking source lanes live.
        for d in dsts {
            match d {
                Dst::Null => {}
                Dst::PosOut(m) => live_out &= !m,
                Dst::Temp(idx, m) => live_temp[idx as usize] &= !m,
            }
        }

        let read_lane_mask = match opcode {
            OpCode::Dp2 => 0b0011,
            OpCode::Dp3 => 0b0111,
            OpCode::Dp4 => 0b1111,
            _ => eff_dst_mask,
        };

        let mut compiled_srcs = [ZERO_SRC; 4];
        for (s_i, op) in ins.operands[ndst..].iter().enumerate() {
            let Some(src) = compile_src(op) else {
                return VsCover::Unprovable(VsReject::UnsupportedOperand);
            };
            if !modifier_allowed(opcode, s_i, src.modifier) {
                return VsCover::Unprovable(VsReject::UnsupportedOperand);
            }
            compiled_srcs[s_i] = src;

            // Project live destination lanes through the operand's swizzle.
            let mut src_lanes = 0u8;
            for c in 0..4 {
                if read_lane_mask & (1 << c) != 0 {
                    src_lanes |= 1 << src.swizzle[c];
                }
            }

            let mut mark_input_lane = |reg_idx: u8, lane_mask: u8| -> Result<(), VsReject> {
                let mut rem = lane_mask;
                if let Some((vr, vl)) = sv_vertex_id
                    && vr == reg_idx
                    && rem & (1 << vl) != 0
                {
                    uses_vertex_id = true;
                    rem &= !(1 << vl);
                }
                if let Some((ir, il)) = sv_instance_id
                    && ir == reg_idx
                    && rem & (1 << il) != 0
                {
                    uses_instance_id = true;
                    rem &= !(1 << il);
                }
                if rem != 0 {
                    // Reject reading undeclared input lanes (Metal zeroes them while
                    // `decode_vertex_attr` sets `w = 1.0`) or shared/multi-element regs.
                    let r = reg_idx as usize;
                    if user_elem_count[r] != 1 || (rem & !user_input_mask[r]) != 0 {
                        return Err(VsReject::UnsupportedInput);
                    }
                    used_inputs |= 1u32 << reg_idx;
                }
                Ok(())
            };

            let mut mark_rel = |rel: Option<RelIndex>| -> Result<(), VsReject> {
                if let Some(r) = rel {
                    match r {
                        RelIndex::Temp(idx, lane) => {
                            live_temp[idx as usize] |= 1 << lane;
                            temp_count = temp_count.max(idx as usize + 1);
                        }
                        RelIndex::Input(idx, lane) => mark_input_lane(idx, 1 << lane)?,
                    }
                }
                Ok(())
            };

            match src.kind {
                SrcKind::Temp(idx) => {
                    live_temp[idx as usize] |= src_lanes;
                    temp_count = temp_count.max(idx as usize + 1);
                }
                SrcKind::Input(idx) => {
                    if let Err(rej) = mark_input_lane(idx, src_lanes) {
                        return VsCover::Unprovable(rej);
                    }
                }
                SrcKind::Imm(_) => {}
                SrcKind::Icb { imm, rel } => {
                    if icb.is_empty() || (rel.is_none() && (imm as usize) >= icb.len()) {
                        return VsCover::Unprovable(VsReject::UnsupportedOperand);
                    }
                    if let Err(rej) = mark_rel(rel) {
                        return VsCover::Unprovable(rej);
                    }
                }
                SrcKind::Cb { slot, imm, rel } => {
                    let decl_len = cb_decl_size[slot as usize];
                    if decl_len == 0 || (rel.is_none() && imm >= decl_len) {
                        return VsCover::Unprovable(VsReject::UnsupportedOperand);
                    }
                    used_cbs |= 1u16 << slot;
                    if rel.is_some() {
                        cb_max_row[slot as usize] = u32::MAX;
                        if let Err(rej) = mark_rel(rel) {
                            return VsCover::Unprovable(rej);
                        }
                    } else if cb_max_row[slot as usize] != u32::MAX {
                        cb_max_row[slot as usize] =
                            cb_max_row[slot as usize].max(imm.saturating_add(1));
                    }
                }
            }
        }

        slice.push(SliceOp {
            op: opcode,
            saturate: ins.saturate,
            dst0: dsts[0],
            dst1: dsts[1],
            srcs: compiled_srcs,
        });
        if slice.len() > MAX_SLICE_OPS {
            return VsCover::Unprovable(VsReject::TooComplex);
        }
    }

    if live_out != 0 || live_temp.iter().any(|&m| m != 0) {
        return VsCover::Unprovable(VsReject::PartialPosition);
    }

    slice.reverse();
    let prog = PosProgram {
        used_inputs,
        used_cbs,
        cb_max_row,
        cb_decl_size,
        uses_vertex_id,
        uses_instance_id,
        sv_vertex_id,
        sv_instance_id,
        temp_count: temp_count as u8,
        icb,
        ops: slice,
    };

    if prog.used_inputs == 0 && prog.used_cbs == 0 && !prog.uses_instance_id {
        let zero_in = [[0u32; 4]; MAX_INPUTS];
        let mut pos = [None; 6];
        let mut err = [[0.0f64; 4]; 6];
        for vid in 0..6 {
            if let Some((p, e)) = prog.eval_vertex_with_err(&zero_in, vid as u32, 0, |_, _| [0; 4])
            {
                pos[vid] = Some(p);
                err[vid] = e;
            }
        }
        // Require at least the first triangle (vid 0..3) to evaluate cleanly.
        if pos[0].is_none() || pos[1].is_none() || pos[2].is_none() {
            return VsCover::Unprovable(VsReject::NonFiniteStatic);
        }
        return VsCover::Static(Box::new(StaticVerts { pos, err }));
    }

    VsCover::Eval(Box::new(prog))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ShaderKind;
    use crate::asm::{Asm, Idx, Opnd, Sig, cb, o, r, rs, shader, sv, v};
    use crate::opcodes::reg;

    fn dcl_temps(a: &mut Asm, n: u32) {
        a.full("dcl_temps", 0, &[], &[], &[n]);
    }

    fn dcl_cb(a: &mut Asm, slot: u32, size: u32) {
        a.ins(
            "dcl_constant_buffer",
            &[Opnd::src(reg::CONSTANT_BUFFER, &[slot, size], "xyzw")],
        );
    }

    fn icb_rel(imm: u32, rel_reg: u32, rel_lane: &str) -> Opnd {
        Opnd::new(
            reg::IMMEDIATE_CONSTANT_BUFFER,
            4,
            (1, 0b11_10_01_00),
            &[Idx::Rel(imm, Opnd::sel1(reg::TEMP, &[rel_reg], rel_lane))],
        )
    }

    fn fbits(v: [f32; 4]) -> [u32; 4] {
        v.map(f32::to_bits)
    }

    fn no_cb(_slot: usize, _row: usize) -> [u32; 4] {
        [0; 4]
    }

    fn assert_pos_close(got: [f32; 4], want: [f32; 4]) {
        for i in 0..4 {
            assert!(
                (got[i] - want[i]).abs() <= 1e-6,
                "lane {i}: got {got:?}, want {want:?}"
            );
        }
    }

    #[test]
    fn ps_clean_is_unconditional() {
        let mut a = Asm::new(ShaderKind::Pixel, 5, 0);
        a.ins("mov", &[o(0, "xyzw"), Opnd::immf([1.0, 0.5, 0.25, 1.0])])
            .ins("ret", &[]);
        let bytes = shader(&[], &[Sig::f("SV_Target", 0, sv::TARGET, 0, 0xf)], &a);
        match analyze(&bytes) {
            ShaderCover::Pixel(p) => {
                assert_eq!(
                    p,
                    PsCover {
                        has_discard: false,
                        writes_coverage: false,
                        writes_depth: false,
                    }
                );
                assert!(p.is_unconditional());
            }
            other => panic!("expected Pixel, got {other:?}"),
        }
    }

    #[test]
    fn ps_discard_detected() {
        let mut a = Asm::new(ShaderKind::Pixel, 5, 0);
        dcl_temps(&mut a, 1);
        a.ins("mov", &[r(0, "x"), Opnd::immf([1.0, 0.0, 0.0, 0.0])])
            .insc("discard", 1 << 7, &[Opnd::sel1(reg::TEMP, &[0], "x")])
            .ins("mov", &[o(0, "xyzw"), Opnd::immf([1.0, 0.0, 0.0, 1.0])])
            .ins("ret", &[]);
        let bytes = shader(&[], &[Sig::f("SV_Target", 0, sv::TARGET, 0, 0xf)], &a);
        match analyze(&bytes) {
            ShaderCover::Pixel(p) => {
                assert!(p.has_discard);
                assert!(!p.is_unconditional());
            }
            other => panic!("expected Pixel, got {other:?}"),
        }
    }

    #[test]
    fn ps_coverage_mask_detected() {
        let mut a = Asm::new(ShaderKind::Pixel, 5, 0);
        a.ins("mov", &[o(0, "xyzw"), Opnd::immf([1.0, 0.0, 0.0, 1.0])])
            .ins(
                "mov",
                &[
                    Opnd::scalar(reg::OUTPUT_COVERAGE_MASK, &[]),
                    Opnd::imm1(0x1),
                ],
            )
            .ins("ret", &[]);
        let bytes = shader(&[], &[Sig::f("SV_Target", 0, sv::TARGET, 0, 0xf)], &a);
        match analyze(&bytes) {
            ShaderCover::Pixel(p) => {
                assert!(p.writes_coverage);
                assert!(!p.is_unconditional());
            }
            other => panic!("expected Pixel, got {other:?}"),
        }
    }

    #[test]
    fn ps_depth_and_stencil_ref_outputs_detected() {
        for out_reg in [
            reg::OUTPUT_DEPTH,
            reg::OUTPUT_DEPTH_GREATER_EQUAL,
            reg::OUTPUT_DEPTH_LESS_EQUAL,
            reg::OUTPUT_STENCIL_REF,
        ] {
            let mut a = Asm::new(ShaderKind::Pixel, 5, 0);
            a.ins("mov", &[o(0, "xyzw"), Opnd::immf([1.0, 0.0, 0.0, 1.0])])
                .ins(
                    "mov",
                    &[Opnd::scalar(out_reg, &[]), Opnd::imm1(0.5f32.to_bits())],
                )
                .ins("ret", &[]);
            let bytes = shader(&[], &[Sig::f("SV_Target", 0, sv::TARGET, 0, 0xf)], &a);
            match analyze(&bytes) {
                ShaderCover::Pixel(p) => {
                    assert!(p.writes_depth, "out_reg {out_reg:#x} not flagged");
                    assert!(!p.is_unconditional());
                }
                other => panic!("expected Pixel, got {other:?}"),
            }
        }
    }

    #[test]
    fn ps_malformed_bytecode_never_panics() {
        assert!(matches!(analyze(&[]), ShaderCover::Other));
        assert!(matches!(analyze(b"DXBCgarbage"), ShaderCover::Other));
    }

    #[test]
    fn vs_sv_vertexid_bit_hack_static() {
        // float2 uv = float2((vid << 1) & 2, vid & 2);
        // o0 = float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
        let mut a = Asm::new(ShaderKind::Vertex, 5, 0);
        dcl_temps(&mut a, 1);
        a.ins("ishl", &[r(0, "x"), v(0, "x"), Opnd::imm([1, 0, 0, 0])])
            .ins("and", &[r(0, "x"), rs(0, "x"), Opnd::imm([2, 0, 0, 0])])
            .ins("and", &[r(0, "y"), v(0, "x"), Opnd::imm([2, 2, 0, 0])])
            .ins("utof", &[r(0, "xy"), rs(0, "xyzw")])
            .ins(
                "mad",
                &[
                    o(0, "xy"),
                    rs(0, "xyzw"),
                    Opnd::immf([2.0, -2.0, 0.0, 0.0]),
                    Opnd::immf([-1.0, 1.0, 0.0, 0.0]),
                ],
            )
            .ins("mov", &[o(0, "zw"), Opnd::immf([0.0, 0.0, 0.0, 1.0])])
            .ins("ret", &[]);
        let bytes = shader(
            &[Sig("SV_VertexID", 0, sv::VERTEX_ID, 1, 0, 1)],
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a,
        );
        match analyze(&bytes) {
            ShaderCover::Vertex(VsCover::Static(sv)) => {
                assert_pos_close(sv.pos[0].unwrap(), [-1.0, 1.0, 0.0, 1.0]);
                assert_pos_close(sv.pos[1].unwrap(), [3.0, 1.0, 0.0, 1.0]);
                assert_pos_close(sv.pos[2].unwrap(), [-1.0, -3.0, 0.0, 1.0]);
            }
            other => panic!("expected Static, got {other:?}"),
        }
    }

    #[test]
    fn vs_movc_ternary_and_neg_zero_condition_static() {
        // Test movc(-0.0f, a, b) == a (raw u32 != 0), plus ternary fullscreen triangle.
        let mut a = Asm::new(ShaderKind::Vertex, 5, 0);
        dcl_temps(&mut a, 2);
        a.ins("ieq", &[r(0, "x"), v(0, "x"), Opnd::imm([2, 0, 0, 0])])
            .ins("ieq", &[r(0, "y"), v(0, "x"), Opnd::imm([1, 1, 0, 0])])
            .ins(
                "movc",
                &[
                    o(0, "x"),
                    rs(0, "x"),
                    Opnd::immf([3.0, 0.0, 0.0, 0.0]),
                    Opnd::immf([-1.0, 0.0, 0.0, 0.0]),
                ],
            )
            .ins(
                "movc",
                &[
                    o(0, "y"),
                    rs(0, "y"),
                    Opnd::immf([0.0, -3.0, 0.0, 0.0]),
                    Opnd::immf([0.0, 1.0, 0.0, 0.0]),
                ],
            )
            // movc with -0.0f (0x8000_0000 != 0) MUST pick 0.25, NOT 0.75!
            .ins(
                "movc",
                &[
                    o(0, "z"),
                    Opnd::imm([0x8000_0000; 4]),
                    Opnd::immf([0.25; 4]),
                    Opnd::immf([0.75; 4]),
                ],
            )
            .ins("mov", &[o(0, "w"), Opnd::immf([1.0; 4])])
            .ins("ret", &[]);
        let bytes = shader(
            &[Sig("SV_VertexID", 0, sv::VERTEX_ID, 1, 0, 1)],
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a,
        );
        match analyze(&bytes) {
            ShaderCover::Vertex(VsCover::Static(sv)) => {
                assert_pos_close(sv.pos[0].unwrap(), [-1.0, 1.0, 0.25, 1.0]);
                assert_pos_close(sv.pos[1].unwrap(), [-1.0, -3.0, 0.25, 1.0]);
                assert_pos_close(sv.pos[2].unwrap(), [3.0, 1.0, 0.25, 1.0]);
            }
            other => panic!("expected Static, got {other:?}"),
        }
    }

    #[test]
    fn vs_icb_lookup_table_static() {
        let mut a = Asm::new(ShaderKind::Vertex, 5, 0);
        let rows: Vec<u32> = [
            [-1.0f32, 1.0, 0.0, 1.0],
            [3.0, 1.0, 0.0, 1.0],
            [-1.0, -3.0, 0.0, 1.0],
        ]
        .into_iter()
        .flatten()
        .map(f32::to_bits)
        .collect();
        a.icb(&rows);
        dcl_temps(&mut a, 1);
        a.ins("mov", &[r(0, "x"), v(0, "x")])
            .ins("mov", &[o(0, "xyzw"), icb_rel(0, 0, "x")])
            .ins("ret", &[]);
        let bytes = shader(
            &[Sig("SV_VertexID", 0, sv::VERTEX_ID, 1, 0, 1)],
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a,
        );
        match analyze(&bytes) {
            ShaderCover::Vertex(VsCover::Static(sv)) => {
                assert_pos_close(sv.pos[0].unwrap(), [-1.0, 1.0, 0.0, 1.0]);
                assert_pos_close(sv.pos[1].unwrap(), [3.0, 1.0, 0.0, 1.0]);
                assert_pos_close(sv.pos[2].unwrap(), [-1.0, -3.0, 0.0, 1.0]);
                // OOB ICB row 3 returns None (never relies on undefined D3D/Metal OOB semantics).
                assert!(sv.pos[3].is_none());
            }
            other => panic!("expected Static, got {other:?}"),
        }
    }

    #[test]
    fn vs_backward_slice_ignores_unrelated_texture_sample() {
        let mut a = Asm::new(ShaderKind::Vertex, 5, 0);
        dcl_temps(&mut a, 1);
        a.ins(
            "sample_l",
            &[
                o(1, "xyzw"),
                Opnd::immf([0.5, 0.5, 0.0, 0.0]),
                Opnd::src(reg::RESOURCE, &[0], "xyzw"),
                Opnd::bare(reg::SAMPLER, &[0]),
                Opnd::imm1(0.0f32.to_bits()),
            ],
        )
        .ins("ishl", &[r(0, "x"), v(0, "x"), Opnd::imm([1, 0, 0, 0])])
        .ins("and", &[r(0, "x"), rs(0, "x"), Opnd::imm([2, 0, 0, 0])])
        .ins("and", &[r(0, "y"), v(0, "x"), Opnd::imm([2, 2, 0, 0])])
        .ins("utof", &[r(0, "xy"), rs(0, "xyzw")])
        .ins(
            "mad",
            &[
                o(0, "xy"),
                rs(0, "xyzw"),
                Opnd::immf([2.0, -2.0, 0.0, 0.0]),
                Opnd::immf([-1.0, 1.0, 0.0, 0.0]),
            ],
        )
        .ins("mov", &[o(0, "zw"), Opnd::immf([0.0, 0.0, 0.0, 1.0])])
        .ins("ret", &[]);
        let bytes = shader(
            &[Sig("SV_VertexID", 0, sv::VERTEX_ID, 1, 0, 1)],
            &[
                Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
                Sig::f("TEXCOORD", 0, 0, 1, 0xf),
            ],
            &a,
        );
        assert!(matches!(
            analyze(&bytes),
            ShaderCover::Vertex(VsCover::Static(_))
        ));
    }

    #[test]
    fn vs_vb_passthrough_and_cb_dp4_ortho_matrix_eval() {
        let mut a = Asm::new(ShaderKind::Vertex, 4, 0);
        dcl_cb(&mut a, 0, 4);
        a.ins("dp4", &[o(0, "x"), v(0, "xyzw"), cb(0, 0, "xyzw")])
            .ins("dp4", &[o(0, "y"), v(0, "xyzw"), cb(0, 1, "xyzw")])
            .ins("dp4", &[o(0, "z"), v(0, "xyzw"), cb(0, 2, "xyzw")])
            .ins("dp4", &[o(0, "w"), v(0, "xyzw"), cb(0, 3, "xyzw")])
            .ins("ret", &[]);
        let bytes = shader(
            &[Sig::f("POSITION", 0, 0, 0, 0xf)],
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a,
        );
        let prog = match analyze(&bytes) {
            ShaderCover::Vertex(VsCover::Eval(p)) => p,
            other => panic!("expected Eval, got {other:?}"),
        };
        assert_eq!(prog.used_inputs, 1);
        assert_eq!(prog.used_cbs, 1);
        assert_eq!(prog.cb_max_row[0], 4);
        let mat = [
            fbits([2.0, 0.0, 0.0, -1.0]),
            fbits([0.0, -2.0, 0.0, 1.0]),
            fbits([0.0, 0.0, 0.5, 0.25]),
            fbits([0.0, 0.0, 0.0, 1.0]),
        ];
        let mut inputs = [[0u32; 4]; MAX_INPUTS];
        inputs[0] = fbits([1.0, 1.0, 0.5, 1.0]);
        let pos = prog
            .eval_vertex(&inputs, 0, 0, |s, row| {
                if s == 0 && row < mat.len() {
                    mat[row]
                } else {
                    [0; 4]
                }
            })
            .expect("eval");
        assert_pos_close(pos, [1.0, -1.0, 0.5, 1.0]);
    }

    #[test]
    fn vs_two_dest_imul_udiv_and_rel_cb_liveness_eval() {
        let mut a = Asm::new(ShaderKind::Vertex, 5, 0);
        dcl_temps(&mut a, 2);
        dcl_cb(&mut a, 0, 3);
        a.ins(
            "imul",
            &[
                Opnd::bare(reg::NULL, &[]),
                r(0, "x"),
                v(0, "x"),
                Opnd::imm([1, 0, 0, 0]),
            ],
        )
        .ins(
            "udiv",
            &[
                r(1, "x"),
                r(1, "y"),
                Opnd::imm([10, 0, 0, 0]),
                Opnd::imm([0, 0, 0, 0]),
            ],
        )
        .ins(
            "mov",
            &[
                o(0, "xy"),
                Opnd::new(
                    reg::CONSTANT_BUFFER,
                    4,
                    (1, 0b11_10_01_00),
                    &[Idx::Imm(0), Idx::Rel(1, Opnd::sel1(reg::TEMP, &[0], "x"))],
                ),
            ],
        )
        .ins("ieq", &[r(1, "z"), rs(1, "x"), Opnd::imm([0xFFFF_FFFF; 4])])
        .ins(
            "movc",
            &[
                o(0, "z"),
                rs(1, "z"),
                Opnd::immf([0.5; 4]),
                Opnd::immf([0.0; 4]),
            ],
        )
        .ins("mov", &[o(0, "w"), Opnd::immf([1.0; 4])])
        .ins("ret", &[]);
        let bytes = shader(
            &[Sig("SV_VertexID", 0, sv::VERTEX_ID, 1, 0, 1)],
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a,
        );
        let prog = match analyze(&bytes) {
            ShaderCover::Vertex(VsCover::Eval(p)) => p,
            other => panic!("expected Eval, got {other:?}"),
        };
        assert_eq!(prog.used_cbs, 1);
        assert_eq!(prog.cb_max_row[0], u32::MAX);
        let rows = [
            fbits([0.0, 0.0, 0.0, 0.0]),
            fbits([-1.0, 1.0, 0.0, 0.0]),
            fbits([3.0, 1.0, 0.0, 0.0]),
        ];
        let inputs = [[0u32; 4]; MAX_INPUTS];
        let p0 = prog
            .eval_vertex(&inputs, 0, 0, |_, row| {
                rows.get(row).copied().unwrap_or([0; 4])
            })
            .expect("p0");
        let p1 = prog
            .eval_vertex(&inputs, 1, 0, |_, row| {
                rows.get(row).copied().unwrap_or([0; 4])
            })
            .expect("p1");
        assert_pos_close(p0, [-1.0, 1.0, 0.5, 1.0]);
        assert_pos_close(p1, [3.0, 1.0, 0.5, 1.0]);
    }

    #[test]
    fn vs_frc_round_ne_and_int_vertex_bits_eval() {
        let mut a = Asm::new(ShaderKind::Vertex, 5, 0);
        dcl_temps(&mut a, 2);
        a.ins("frc", &[o(0, "x"), Opnd::immf([-0.25; 4])])
            .ins("round_ne", &[o(0, "y"), Opnd::immf([2.5; 4])])
            .ins(
                "ubfe",
                &[r(0, "z"), Opnd::imm([4; 4]), Opnd::imm([0; 4]), v(0, "x")],
            )
            .ins("utof", &[o(0, "z"), rs(0, "z")])
            .ins("mov", &[o(0, "w"), Opnd::immf([1.0; 4])])
            .ins("ret", &[]);
        let bytes = shader(
            &[Sig("POSITION", 0, 0, 1, 0, 0x1)],
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a,
        );
        let prog = match analyze(&bytes) {
            ShaderCover::Vertex(VsCover::Eval(p)) => p,
            other => panic!("expected Eval, got {other:?}"),
        };
        let mut inputs = [[0u32; 4]; MAX_INPUTS];
        inputs[0] = [0x15, 0, 0, 1];
        let pos = prog.eval_vertex(&inputs, 0, 0, no_cb).expect("eval");
        assert_pos_close(pos, [0.75, 2.0, 5.0, 1.0]);
    }

    #[test]
    fn vs_rejects_sm51() {
        let mut a = Asm::new(ShaderKind::Vertex, 5, 1);
        a.ins("mov", &[o(0, "xyzw"), Opnd::immf([0.0, 0.0, 0.0, 1.0])])
            .ins("ret", &[]);
        let bytes = shader(&[], &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)], &a);
        assert!(matches!(
            analyze(&bytes),
            ShaderCover::Vertex(VsCover::Unprovable(VsReject::Sm51))
        ));
    }

    #[test]
    fn vs_rejects_clip_cull_layer_viewport_outputs() {
        let cases = [
            (
                "SV_ClipDistance",
                sv::CLIP_DISTANCE,
                VsReject::HasClipOrCull,
            ),
            (
                "SV_CullDistance",
                sv::CULL_DISTANCE,
                VsReject::HasClipOrCull,
            ),
            (
                "SV_RenderTargetArrayIndex",
                sv::RENDER_TARGET_ARRAY_INDEX,
                VsReject::WritesLayerOrViewport,
            ),
            (
                "SV_ViewportArrayIndex",
                sv::VIEWPORT_ARRAY_INDEX,
                VsReject::WritesLayerOrViewport,
            ),
        ];
        for (sem, sv_id, want) in cases {
            let mut a = Asm::new(ShaderKind::Vertex, 5, 0);
            a.ins("mov", &[o(0, "xyzw"), Opnd::immf([0.0, 0.0, 0.0, 1.0])])
                .ins("mov", &[o(1, "x"), Opnd::immf([1.0; 4])])
                .ins("ret", &[]);
            let bytes = shader(
                &[],
                &[
                    Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
                    Sig::f(sem, 0, sv_id, 1, 0x1),
                ],
                &a,
            );
            assert!(
                matches!(analyze(&bytes), ShaderCover::Vertex(VsCover::Unprovable(r)) if r == want),
                "{sem} should reject with {want:?}"
            );
        }
    }

    #[test]
    fn vs_rejects_conditional_position_and_control_flow() {
        let mut a = Asm::new(ShaderKind::Vertex, 5, 0);
        dcl_temps(&mut a, 1);
        a.ins("mov", &[o(0, "xyzw"), Opnd::immf([0.0, 0.0, 0.0, 1.0])])
            .insc("if", 1 << 7, &[Opnd::sel1(reg::INPUT, &[0], "x")])
            .ins("mov", &[o(0, "x"), Opnd::immf([1.0; 4])])
            .ins("endif", &[])
            .ins("ret", &[]);
        let bytes = shader(
            &[Sig("SV_VertexID", 0, sv::VERTEX_ID, 1, 0, 1)],
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a,
        );
        assert!(matches!(
            analyze(&bytes),
            ShaderCover::Vertex(VsCover::Unprovable(VsReject::ControlFlow))
        ));
    }

    #[test]
    fn vs_rejects_unmodeled_dynamic_indexing_and_unsupported_op() {
        let mut a = Asm::new(ShaderKind::Vertex, 5, 0);
        dcl_temps(&mut a, 1);
        a.ins("mov", &[r(0, "x"), v(0, "x")])
            .ins(
                "mov",
                &[
                    o(0, "xyzw"),
                    Opnd::new(
                        reg::INDEXABLE_TEMP,
                        4,
                        (1, 0b11_10_01_00),
                        &[Idx::Imm(0), Idx::Rel(0, Opnd::sel1(reg::TEMP, &[0], "x"))],
                    ),
                ],
            )
            .ins("ret", &[]);
        let bytes = shader(
            &[Sig("SV_VertexID", 0, sv::VERTEX_ID, 1, 0, 1)],
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a,
        );
        assert!(matches!(
            analyze(&bytes),
            ShaderCover::Vertex(VsCover::Unprovable(VsReject::UnsupportedOperand))
        ));

        let mut b = Asm::new(ShaderKind::Vertex, 5, 0);
        b.ins(
            "sample_l",
            &[
                o(0, "xyzw"),
                Opnd::immf([0.5, 0.5, 0.0, 0.0]),
                Opnd::src(reg::RESOURCE, &[0], "xyzw"),
                Opnd::bare(reg::SAMPLER, &[0]),
                Opnd::imm1(0.0f32.to_bits()),
            ],
        )
        .ins("ret", &[]);
        let bytes_b = shader(&[], &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)], &b);
        assert!(matches!(
            analyze(&bytes_b),
            ShaderCover::Vertex(VsCover::Unprovable(VsReject::UnsupportedOp))
        ));
    }

    #[test]
    fn vs_rejects_partial_position_and_over_op_budget() {
        let mut a = Asm::new(ShaderKind::Vertex, 5, 0);
        a.ins("mov", &[o(0, "xy"), Opnd::immf([0.0, 0.0, 0.0, 0.0])])
            .ins("ret", &[]);
        let bytes = shader(&[], &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)], &a);
        assert!(matches!(
            analyze(&bytes),
            ShaderCover::Vertex(VsCover::Unprovable(VsReject::PartialPosition))
        ));

        let mut b = Asm::new(ShaderKind::Vertex, 5, 0);
        dcl_temps(&mut b, 1);
        b.ins("mov", &[r(0, "xyzw"), v(0, "xyzw")]);
        for _ in 0..70 {
            b.ins("add", &[r(0, "xyzw"), rs(0, "xyzw"), Opnd::immf([1.0; 4])]);
        }
        b.ins("mov", &[o(0, "xyzw"), rs(0, "xyzw")]).ins("ret", &[]);
        let bytes_b = shader(
            &[Sig::f("POSITION", 0, 0, 0, 0xf)],
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &b,
        );
        assert!(matches!(
            analyze(&bytes_b),
            ShaderCover::Vertex(VsCover::Unprovable(VsReject::TooComplex))
        ));
    }

    #[test]
    fn vs_rejects_uninitialized_temp_and_too_many_temps() {
        // Reading an unwritten temp lane into SV_Position must be rejected (undefined on GPU).
        let mut a = Asm::new(ShaderKind::Vertex, 5, 0);
        dcl_temps(&mut a, 1);
        a.ins("mov", &[r(0, "xyz"), Opnd::immf([0.0, 0.0, 0.0, 0.0])])
            .ins("mov", &[o(0, "xyzw"), rs(0, "xyzw")]) // r0.w never written!
            .ins("ret", &[]);
        let bytes = shader(&[], &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)], &a);
        assert!(matches!(
            analyze(&bytes),
            ShaderCover::Vertex(VsCover::Unprovable(VsReject::PartialPosition))
        ));

        // dcl_temps > MAX_TEMPS (64) rejected.
        let mut b = Asm::new(ShaderKind::Vertex, 5, 0);
        dcl_temps(&mut b, 65);
        b.ins("mov", &[o(0, "xyzw"), Opnd::immf([0.0, 0.0, 0.0, 1.0])])
            .ins("ret", &[]);
        let bytes_b = shader(&[], &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)], &b);
        assert!(matches!(
            analyze(&bytes_b),
            ShaderCover::Vertex(VsCover::Unprovable(VsReject::TooManyTemps))
        ));
    }

    #[test]
    fn vs_bfi_ibfe_ftoi_ftou_saturate_and_instance_id() {
        // Test bitfield ops, float-to-int clamping (NaN/overflow), saturate, and SV_InstanceID.
        let mut a = Asm::new(ShaderKind::Vertex, 5, 0);
        dcl_temps(&mut a, 2);
        // r0.x = ibfe(width=4, offset=4, 0x0000_00F0) = -1i32
        a.ins(
            "ibfe",
            &[
                r(0, "x"),
                Opnd::imm([4; 4]),
                Opnd::imm([4; 4]),
                Opnd::imm([0xF0; 4]),
            ],
        )
        // r0.y = bfi(width=4, offset=0, 0x5, 0x10) = 0x15 (21)
        .ins(
            "bfi",
            &[
                r(0, "y"),
                Opnd::imm([4; 4]),
                Opnd::imm([0; 4]),
                Opnd::imm([0x5; 4]),
                Opnd::imm([0x10; 4]),
            ],
        )
        // r0.z = ftoi(NaN) = 0
        .ins("ftoi", &[r(0, "z"), Opnd::imm([f32::NAN.to_bits(); 4])])
        // r0.w = ftou(-5.0) = 0, then iadd with SV_InstanceID (v0.x)
        .ins("ftou", &[r(0, "w"), Opnd::immf([-5.0; 4])])
        .ins("iadd", &[r(0, "w"), rs(0, "wwww"), v(0, "xxxx")])
        .ins("itof", &[r(1, "xyzw"), rs(0, "xyzw")])
        // saturate on mov: -1 -> 0, 21 -> 1, 0 -> 0, instance_id -> clamp(0, 1)
        .insc("mov", 4, &[o(0, "xyzw"), rs(1, "xyzw")])
        .ins("ret", &[]);
        let bytes = shader(
            &[Sig("SV_InstanceID", 0, sv::INSTANCE_ID, 1, 0, 1)],
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a,
        );
        match analyze(&bytes) {
            ShaderCover::Vertex(VsCover::Eval(prog)) => {
                assert!(prog.uses_instance_id);
                assert_eq!(prog.used_inputs, 0);
                let got = prog
                    .eval_vertex(&[[0; 4]; MAX_INPUTS], 0, 3, no_cb)
                    .expect("eval");
                assert_pos_close(got, [0.0, 1.0, 0.0, 1.0]);
            }
            other => panic!("expected Eval with SV_InstanceID, got {other:?}"),
        }
    }

    #[test]
    fn vs_adversarial_review_regressions() {
        // 1. Non-Mask / 0-dim OUTPUT dest write after fullscreen write MUST reject (not skip).
        let mut a1 = Asm::new(ShaderKind::Vertex, 5, 0);
        a1.ins("mov", &[o(0, "xyzw"), Opnd::immf([0.0, 0.0, 0.0, 1.0])])
            .ins(
                "mov",
                &[
                    Opnd::new(reg::OUTPUT, 4, (1, 0b11_10_01_00), &[Idx::Imm(0)]),
                    Opnd::immf([0.0; 4]),
                ],
            )
            .ins("ret", &[]);
        let b1 = shader(&[], &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)], &a1);
        assert!(matches!(
            analyze(&b1),
            ShaderCover::Vertex(VsCover::Unprovable(VsReject::UnsupportedOperand))
        ));

        // 2. Undeclared CB slot rejected; dynamic CB read past dcl_constant_buffer size zeroes.
        let mut a2_undecl = Asm::new(ShaderKind::Vertex, 5, 0);
        a2_undecl
            .ins("mov", &[o(0, "xyzw"), cb(0, 0, "xyzw")])
            .ins("ret", &[]);
        let b2_undecl = shader(
            &[],
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a2_undecl,
        );
        assert!(matches!(
            analyze(&b2_undecl),
            ShaderCover::Vertex(VsCover::Unprovable(VsReject::UnsupportedOperand))
        ));

        let mut a2_oob = Asm::new(ShaderKind::Vertex, 5, 0);
        dcl_temps(&mut a2_oob, 1);
        dcl_cb(&mut a2_oob, 0, 1); // only 1 row declared!
        a2_oob
            .ins("mov", &[r(0, "x"), v(0, "x")])
            .ins(
                "mov",
                &[
                    o(0, "xyzw"),
                    Opnd::new(
                        reg::CONSTANT_BUFFER,
                        4,
                        (1, 0b11_10_01_00),
                        &[Idx::Imm(0), Idx::Rel(0, Opnd::sel1(reg::TEMP, &[0], "x"))],
                    ),
                ],
            )
            .ins("ret", &[]);
        let b2_oob = shader(
            &[Sig("SV_VertexID", 0, sv::VERTEX_ID, 1, 0, 1)],
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a2_oob,
        );
        match analyze(&b2_oob) {
            ShaderCover::Vertex(VsCover::Eval(prog)) => {
                // Backing buffer has row 1 = [9,9,9,9]; dcl_constant_buffer cb0[1] rejects
                // relative OOB row 1 (`None`) rather than assuming zero-fill (880 N1).
                let p0 = prog
                    .eval_vertex(&[[0; 4]; MAX_INPUTS], 0, 0, |_, _| fbits([1.0; 4]))
                    .unwrap();
                assert_pos_close(p0, [1.0; 4]);
                assert!(
                    prog.eval_vertex(&[[0; 4]; MAX_INPUTS], 1, 0, |_, _| fbits([9.0; 4]))
                        .is_none()
                );
            }
            other => panic!("expected Eval, got {other:?}"),
        }

        // 3. `movc` condition modifier rejected; integer `abs` modifier rejected.
        let mut a3 = Asm::new(ShaderKind::Vertex, 5, 0);
        a3.ins(
            "movc",
            &[
                o(0, "xyzw"),
                Opnd::immf([0.0; 4]).negate(),
                Opnd::immf([1.0; 4]),
                Opnd::immf([0.0; 4]),
            ],
        )
        .ins("ret", &[]);
        let b3 = shader(&[], &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)], &a3);
        assert!(matches!(
            analyze(&b3),
            ShaderCover::Vertex(VsCover::Unprovable(VsReject::UnsupportedOperand))
        ));

        let mut a3_abs = Asm::new(ShaderKind::Vertex, 5, 0);
        dcl_temps(&mut a3_abs, 1);
        a3_abs
            .ins(
                "iadd",
                &[
                    r(0, "xyzw"),
                    Opnd::imm([0xFFFF_FFFF; 4]).abs(),
                    Opnd::imm([0; 4]),
                ],
            )
            .ins("itof", &[o(0, "xyzw"), rs(0, "xyzw")])
            .ins("ret", &[]);
        let b3_abs = shader(
            &[],
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a3_abs,
        );
        assert!(matches!(
            analyze(&b3_abs),
            ShaderCover::Vertex(VsCover::Unprovable(VsReject::UnsupportedOperand))
        ));

        // 4. `SV_VertexID` with `system_value == 0` rejected (matches `msl/io.rs`).
        let mut a4 = Asm::new(ShaderKind::Vertex, 5, 0);
        a4.ins("utof", &[o(0, "xyzw"), v(0, "xxxx")])
            .ins("ret", &[]);
        let b4 = shader(
            &[Sig("SV_VertexID", 0, 0, 1, 0, 1)], // system_value == 0!
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a4,
        );
        assert!(matches!(
            analyze(&b4),
            ShaderCover::Vertex(VsCover::Unprovable(VsReject::UnsupportedInput))
        ));

        // 5. Reading undeclared lane `.w` of `.xy`-only `v0` input rejected.
        let mut a5 = Asm::new(ShaderKind::Vertex, 5, 0);
        a5.ins("mov", &[o(0, "xyzw"), v(0, "xyzw")]).ins("ret", &[]);
        let b5 = shader(
            &[Sig::f("POSITION", 0, 0, 0, 0x3)], // only .xy declared!
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a5,
        );
        assert!(matches!(
            analyze(&b5),
            ShaderCover::Vertex(VsCover::Unprovable(VsReject::UnsupportedInput))
        ));

        // 6. `frc(-1e-20)` matches Metal `fract()` (< 1.0, i.e., 0x3F7F_FFFF, NOT 1.0).
        let mut a6 = Asm::new(ShaderKind::Vertex, 5, 0);
        a6.ins("frc", &[o(0, "x"), Opnd::immf([-1e-20; 4])])
            .ins("mov", &[o(0, "yzw"), Opnd::immf([0.0, 0.0, 0.0, 1.0])])
            .ins("ret", &[]);
        let b6 = shader(&[], &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)], &a6);
        match analyze(&b6) {
            ShaderCover::Vertex(VsCover::Static(sv)) => {
                let x = sv.pos[0].unwrap()[0];
                assert_eq!(x.to_bits(), 0x3F7F_FFFF);
                assert!(x < 1.0);
            }
            other => panic!("expected Static, got {other:?}"),
        }
    }

    #[test]
    fn review_fixes_c1_c2_m1_n1_and_fp_error_tracking() {
        // C1 (a): `rsq` is rejected outright (Metal `rsqrt` allows up to 4 ULP error).
        let mut a_rsq = Asm::new(ShaderKind::Vertex, 5, 0);
        a_rsq
            .ins("rsq", &[o(0, "x"), Opnd::immf([4.0; 4])])
            .ins("mov", &[o(0, "yzw"), Opnd::immf([0.0, 0.0, 0.0, 1.0])])
            .ins("ret", &[]);
        let b_rsq = shader(
            &[],
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a_rsq,
        );
        assert!(matches!(
            analyze(&b_rsq),
            ShaderCover::Vertex(VsCover::Unprovable(VsReject::UnsupportedOp))
        ));

        // C1 (b) + 880 M2: `dp4` ortho near-plane cancellation tracks nonzero error bound
        // strictly dominating the CPU-vs-FMA divergence (|-8.367e-12|), while exact `mov`
        // keeps `err == 0.0`.
        let mut a_dp4 = Asm::new(ShaderKind::Vertex, 5, 0);
        dcl_cb(&mut a_dp4, 0, 4);
        a_dp4
            .ins("dp4", &[o(0, "x"), v(0, "xyzw"), cb(0, 0, "xyzw")])
            .ins("dp4", &[o(0, "y"), v(0, "xyzw"), cb(0, 1, "xyzw")])
            .ins("dp4", &[o(0, "z"), v(0, "xyzw"), cb(0, 2, "xyzw")])
            .ins("mov", &[o(0, "w"), Opnd::immf([1.0; 4])])
            .ins("ret", &[]);
        let b_dp4 = shader(
            &[Sig::f("POSITION", 0, 0, 0, 0xf)],
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a_dp4,
        );
        let prog = match analyze(&b_dp4) {
            ShaderCover::Vertex(VsCover::Eval(p)) => p,
            other => panic!("expected Eval, got {other:?}"),
        };
        let m22 = 1.0f32 / (100.0 - 0.1);
        let m23 = -0.1f32 / (100.0 - 0.1);
        let mut inputs = [[0u32; 4]; MAX_INPUTS];
        inputs[0] = [-1.0f32, 1.0, 0.1, 1.0].map(f32::to_bits);
        let (pos, err) = prog
            .eval_vertex_with_err(&inputs, 0, 0, |_, row| match row {
                0 => [1.0f32, 0.0, 0.0, 0.0].map(f32::to_bits),
                1 => [0.0f32, 1.0, 0.0, 0.0].map(f32::to_bits),
                2 => [0.0f32, 0.0, m22, m23].map(f32::to_bits),
                _ => [0; 4],
            })
            .expect("dp4 evaluates");
        // Non-FMA CPU evaluates z == 0.0, while FMA Metal evaluates negative (< 0.0);
        // err[2] must strictly exceed the FMA divergence so Z-clip rejects it.
        let fma_z = 0.1f32.mul_add(m22, m23);
        let diff = (f64::from(pos[2]) - f64::from(fma_z)).abs();
        assert!(pos[2] >= 0.0, "pos[2]={}", pos[2]);
        assert!(fma_z < 0.0, "fma_z={fma_z}");
        assert!(err[2] > diff * 10.0, "err[2]={} diff={diff}", err[2]);
        assert!(f64::from(pos[2]) - err[2] < 0.0);
        // Exact `mov o0.w, l(1)` stays untainted (`err[3] == 0.0`).
        assert_eq!(err[3], 0.0);

        // Large canceling terms in `dp4` (1e7 - 1e7) produce a large error bound >> 1e-6.
        let (_, cancel_err) = prog
            .eval_vertex_with_err(&inputs, 0, 0, |_, row| match row {
                0 => [1e7f32, 1e7, 0.0, 0.0].map(f32::to_bits),
                1 => [0.0f32, 1.0, 0.0, 0.0].map(f32::to_bits),
                2 => [0.0f32, 0.0, 0.0, 0.5].map(f32::to_bits),
                _ => [0; 4],
            })
            .expect("canceling dp4 evaluates");
        assert!(cancel_err[0] > 1.0, "cancel_err[0]={}", cancel_err[0]);

        // C1 (c): inexact FP (`dp4`) feeding a discontinuous op (`lt` -> `movc`) returns None.
        let mut a_disc = Asm::new(ShaderKind::Vertex, 5, 0);
        dcl_temps(&mut a_disc, 1);
        dcl_cb(&mut a_disc, 0, 1);
        a_disc
            .ins("dp4", &[r(0, "x"), v(0, "xyzw"), cb(0, 0, "xyzw")])
            .ins("lt", &[r(0, "y"), rs(0, "xxxx"), Opnd::immf([0.0; 4])])
            .ins(
                "movc",
                &[
                    o(0, "xyzw"),
                    rs(0, "yyyy"),
                    Opnd::immf([-1.0, -1.0, 0.0, 1.0]),
                    Opnd::immf([3.0, 3.0, 0.0, 1.0]),
                ],
            )
            .ins("ret", &[]);
        let b_disc = shader(
            &[Sig::f("POSITION", 0, 0, 0, 0xf)],
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a_disc,
        );
        let prog_disc = match analyze(&b_disc) {
            ShaderCover::Vertex(VsCover::Eval(p)) => p,
            other => panic!("expected Eval, got {other:?}"),
        };
        assert!(
            prog_disc
                .eval_vertex_with_err(&inputs, 0, 0, |_, _| [1.0f32, 1.0, 0.0, 0.0]
                    .map(f32::to_bits))
                .is_none()
        );

        // C2 (a): 1-component `Select::None` destination on `o0` must be rejected.
        let mut a_c2_dst = Asm::new(ShaderKind::Vertex, 5, 0);
        a_c2_dst
            .ins("mov", &[o(0, "xyzw"), Opnd::immf([-1.0, 1.0, 0.0, 1.0])])
            .ins(
                "mov",
                &[
                    Opnd::scalar(reg::OUTPUT, &[0]),
                    Opnd::immf([3.0, 0.0, 0.0, 0.0]),
                ],
            )
            .ins("ret", &[]);
        let b_c2_dst = shader(
            &[],
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a_c2_dst,
        );
        assert!(matches!(
            analyze(&b_c2_dst),
            ShaderCover::Vertex(VsCover::Unprovable(VsReject::UnsupportedOperand))
        ));

        // C2 (b): 1-component `Select::None` non-immediate source (`r0`) must be rejected.
        let mut a_c2_src = Asm::new(ShaderKind::Vertex, 5, 0);
        dcl_temps(&mut a_c2_src, 1);
        a_c2_src
            .ins("mov", &[r(0, "xyzw"), Opnd::immf([1.0, 0.0, 0.0, 0.0])])
            .ins("mov", &[o(0, "xy"), Opnd::immf([-1.0, 1.0, 0.0, 0.0])])
            .ins("mov", &[o(0, "zw"), Opnd::scalar(reg::TEMP, &[0])])
            .ins("ret", &[]);
        let b_c2_src = shader(
            &[],
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a_c2_src,
        );
        assert!(matches!(
            analyze(&b_c2_src),
            ShaderCover::Vertex(VsCover::Unprovable(VsReject::UnsupportedOperand))
        ));

        // M1 (a): `SV_VertexID` overlapping user input lane on `(v0, x)` rejected.
        let mut a_m1 = Asm::new(ShaderKind::Vertex, 5, 0);
        a_m1.ins("utof", &[o(0, "xyzw"), v(0, "xxxx")])
            .ins("ret", &[]);
        let b_m1_user = shader(
            &[
                Sig("SV_VertexID", 0, sv::VERTEX_ID, 1, 0, 1),
                Sig::f("POSITION", 0, 0, 0, 0x1),
            ],
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a_m1,
        );
        assert!(matches!(
            analyze(&b_m1_user),
            ShaderCover::Vertex(VsCover::Unprovable(VsReject::UnsupportedInput))
        ));

        // M1 (b): `SV_VertexID` overlapping `SV_InstanceID` on `(v0, x)` rejected.
        let b_m1_sv = shader(
            &[
                Sig("SV_VertexID", 0, sv::VERTEX_ID, 1, 0, 1),
                Sig("SV_InstanceID", 0, sv::INSTANCE_ID, 1, 0, 1),
            ],
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a_m1,
        );
        assert!(matches!(
            analyze(&b_m1_sv),
            ShaderCover::Vertex(VsCover::Unprovable(VsReject::UnsupportedInput))
        ));

        // 880 N1: relative-indexed CB read past `cb_decl_size` returns None (not zero).
        let mut a_n1 = Asm::new(ShaderKind::Vertex, 5, 0);
        dcl_temps(&mut a_n1, 1);
        dcl_cb(&mut a_n1, 0, 2);
        let cb0_rel = Opnd::new(
            reg::CONSTANT_BUFFER,
            4,
            (1, 0b11_10_01_00),
            &[
                crate::asm::Idx::Imm(0),
                crate::asm::Idx::Rel(0, Opnd::sel1(reg::TEMP, &[0], "x")),
            ],
        );
        a_n1.ins("mov", &[r(0, "x"), v(0, "x")])
            .ins("mov", &[o(0, "xyzw"), cb0_rel])
            .ins("ret", &[]);
        let b_n1 = shader(
            &[Sig("SV_VertexID", 0, sv::VERTEX_ID, 1, 0, 1)],
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a_n1,
        );
        let prog_n1 = match analyze(&b_n1) {
            ShaderCover::Vertex(VsCover::Eval(p)) => p,
            other => panic!("expected Eval, got {other:?}"),
        };
        let zero_in = [[0u32; 4]; MAX_INPUTS];
        let row_val = [-1.0f32, 1.0, 0.0, 1.0].map(f32::to_bits);
        // In-bounds row 1 succeeds.
        assert!(
            prog_n1
                .eval_vertex(&zero_in, 1, 0, |_, _| row_val)
                .is_some()
        );
        // OOB row 2 (>= cb_decl_size 2) MUST be rejected (`None`), never treated as zero!
        assert!(
            prog_n1
                .eval_vertex(&zero_in, 2, 0, |_, _| row_val)
                .is_none()
        );
    }
}
