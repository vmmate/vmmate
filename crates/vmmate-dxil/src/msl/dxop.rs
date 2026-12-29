//! dx.op lowering: I/O, math, bit operations, derivatives, compute and wave intrinsics; the
//! resource operations are in `res.rs`.
//!
//! Semantics follow D3D where Metal differs:
//! - `UDiv` by zero gives all ones (quotient and remainder);
//! - `Ubfe` / `Ibfe` / `Bfi` mask widths and offsets to 5 bits;
//! - `FirstbitHi` / `FirstbitSHi` count from the most significant bit (DXC subtracts from
//!   31 itself), `FirstbitLo` from the least; all return ~0 for no bits set;
//! - `FMax` / `FMin` ignore a NaN operand (Metal's `fmax` / `fmin` do);
//! - wave size is the SIMD-group width (32 on Apple GPUs).

use super::{Gen, Result, argv, malformed, unsupported};
use crate::Error;
use crate::container::ShaderKind;
use crate::ir::{Inst, Type, TypeId, ValueId};
use crate::ops;

/// The first SIMD lane that is not a pixel shader helper lane.
const FIRST_LIVE: &str = "ctz(ulong(simd_ballot(!simd_is_helper_thread())))";

/// The largest value of an MSL scalar type (the min reduction's identity).
fn max_value(t: &str) -> Result<String> {
    Ok(match t {
        "float" => "INFINITY".into(),
        "half" => "HUGE_VALH".into(),
        "uint" => "0xFFFFFFFFu".into(),
        "int" => "int(0x7FFFFFFF)".into(),
        "ushort" => "ushort(0xFFFF)".into(),
        "short" => "short(0x7FFF)".into(),
        _ => return unsupported(format!("wave min of {t}")),
    })
}

/// The smallest value of an MSL scalar type (the max reduction's identity).
fn min_value(t: &str) -> Result<String> {
    Ok(match t {
        "float" => "-INFINITY".into(),
        "half" => "-HUGE_VALH".into(),
        "uint" => "0u".into(),
        "int" => "int(0x80000000)".into(),
        "ushort" => "ushort(0)".into(),
        "short" => "short(-0x8000)".into(),
        _ => return unsupported(format!("wave max of {t}")),
    })
}

const H_UBFE: &str = "static inline uint vmm_ubfe(uint w, uint o, uint v) { w &= 31u; o &= 31u; if (w == 0u) return 0u; if (w + o < 32u) return (v << (32u - (w + o))) >> (32u - w); return v >> o; }";
const H_IBFE: &str = "static inline uint vmm_ibfe(uint w, uint o, uint v) { w &= 31u; o &= 31u; if (w == 0u) return 0u; if (w + o < 32u) return uint(int(v << (32u - (w + o))) >> (32u - w)); return uint(int(v) >> o); }";
const H_BFI: &str = "static inline uint vmm_bfi(uint w, uint o, uint v, uint r) { w &= 31u; o &= 31u; uint m = ((1u << w) - 1u) << o; return ((v << o) & m) | (r & ~m); }";
/// D3D's standard sample positions (1/16 pixel from the centre) for 1-16 samples; index out
/// of range: (0, 0). Metal's default 2- and 4-sample positions are the same patterns (Apple
/// GPUs offer 1, 2 and 4 samples; 8 and 16 are D3D's table only).
const H_SAMPLE_POS: &str = "static inline float2 vmm_sample_pos(uint n, uint i) { \
const short2 p2[2] = {short2(4, 4), short2(-4, -4)}; \
const short2 p4[4] = {short2(-2, -6), short2(6, -2), short2(-6, 2), short2(2, 6)}; \
const short2 p8[8] = {short2(1, -3), short2(-1, 3), short2(5, 1), short2(-3, -5), short2(-5, 5), short2(-7, -1), short2(3, 7), short2(7, -7)}; \
const short2 p16[16] = {short2(1, 1), short2(-1, -3), short2(-3, 2), short2(4, -1), short2(-5, -2), short2(2, 5), short2(5, 3), short2(3, -5), short2(-2, 6), short2(0, -7), short2(-4, -6), short2(-6, 4), short2(-8, 0), short2(7, -4), short2(6, 7), short2(-7, -8)}; \
short2 p = short2(0); \
if (i < n) { if (n == 2u) p = p2[i]; else if (n == 4u) p = p4[i]; else if (n == 8u) p = p8[i]; else if (n == 16u) p = p16[i]; } \
return float2(p) / 16.0; }";
const H_MSAD: &str = "static inline uint vmm_msad(uint r, uint s, uint a) { for (uint i = 0u; i < 4u; i++) { uint rb = (r >> (8u * i)) & 0xFFu; uint sb = (s >> (8u * i)) & 0xFFu; if (rb != 0u) a += rb > sb ? rb - sb : sb - rb; } return a; }";

impl Gen<'_> {
    fn arg(&mut self, args: &[ValueId], i: usize) -> Result<String> {
        let v = *args
            .get(i)
            .ok_or_else(|| Error::Malformed("missing dx.op argument".into()))?;
        self.val(v)
    }

    fn arg_const(&self, args: &[ValueId], i: usize) -> Result<i64> {
        args.get(i)
            .and_then(|v| self.const_int(*v))
            .ok_or_else(|| Error::Malformed("dx.op argument is not a constant".into()))
    }

    fn need_kind(&self, k: ShaderKind, what: &str) -> Result<()> {
        if self.kind != k {
            return unsupported(format!("{what} outside {k:?} shaders"));
        }
        Ok(())
    }

    fn struct2(&mut self, r: Option<ValueId>, ty: TypeId, a: &str, b: &str) -> Result<()> {
        let Some(r) = r else { return Ok(()) };
        let name = self.def(r, ty)?;
        let st = self.msl_ty(ty)?;
        self.line(&format!("{name} = {st}{{{a}, {b}}};"));
        Ok(())
    }

    pub(super) fn emit_dxop(&mut self, inst: &Inst, op: u32, args: &[ValueId]) -> Result<()> {
        let r = inst.result;
        let ty = inst.ty;
        let un = |g: &mut Self, f: &str| -> Result<()> {
            let a = g.arg(args, 1)?;
            g.assign(r, ty, &format!("{f}({a})"))
        };
        match op {
            // ---- I/O ----
            ops::LOAD_INPUT => {
                let id = self.arg_const(args, 1)? as u32;
                let row = match self.const_int(argv(args, 2)?) {
                    Some(x) => x as u32,
                    None => return unsupported("dynamically indexed inputs"),
                };
                let col = self.arg_const(args, 3)? as u32;
                if self.kind == ShaderKind::Geometry {
                    let e = self.gs_load_input(id, row, col, argv(args, 4)?, ty)?;
                    self.assign(r, ty, &e)?;
                    return Ok(());
                }
                if matches!(self.kind, ShaderKind::Hull | ShaderKind::Domain) {
                    let e = self.tess_load_input(id, row, col, argv(args, 4)?, ty)?;
                    self.assign(r, ty, &e)?;
                    return Ok(());
                }
                if !self.is_undef(argv(args, 4)?)
                    && self.const_int(argv(args, 4)?).is_some_and(|x| x != 0)
                {
                    return unsupported("per-vertex inputs");
                }
                let e = self.load_input(id, row, col, ty)?;
                self.assign(r, ty, &e)?;
            }
            ops::STORE_OUTPUT => {
                let id = self.arg_const(args, 1)? as u32;
                let row = match self.const_int(argv(args, 2)?) {
                    Some(x) => x as u32,
                    None => return unsupported("dynamically indexed outputs"),
                };
                let col = self.arg_const(args, 3)? as u32;
                let v = self.arg(args, 4)?;
                if self.kind == ShaderKind::Geometry {
                    let vt = self.type_of(argv(args, 4)?)?;
                    self.gs_store_output(id, row, col, &v, vt)?;
                } else if self.kind == ShaderKind::Hull {
                    let vt = self.type_of(argv(args, 4)?)?;
                    self.tess_store(id, row, col, &v, vt)?;
                } else {
                    self.store_output(id, row, col, &v)?;
                }
            }
            // ---- geometry shaders (mesh functions, gs.rs) ----
            ops::EMIT_STREAM | ops::CUT_STREAM | ops::EMIT_THEN_CUT_STREAM => {
                self.need_kind(ShaderKind::Geometry, "Emit / Cut")?;
                if self.arg_const(args, 1)? != 0 {
                    return unsupported("geometry shader streams other than 0");
                }
                if op != ops::CUT_STREAM {
                    self.line("vmm_emit(vmm_e, vmm_o);");
                }
                if op != ops::EMIT_STREAM {
                    self.line("vmm_e.strip = 0u;");
                }
            }
            ops::GS_INSTANCE_ID => {
                self.need_kind(ShaderKind::Geometry, "SV_GSInstanceID")?;
                self.assign(r, ty, "vmm_gsi")?;
            }
            // ---- handles and resources ----
            ops::CREATE_HANDLE
            | ops::CREATE_HANDLE_FROM_BINDING
            | ops::ANNOTATE_HANDLE
            | ops::CREATE_HANDLE_FROM_HEAP => {
                let r = r.ok_or_else(|| Error::Malformed("handle result".into()))?;
                self.create_handle(r, op, args)?;
            }
            ops::C_BUFFER_LOAD_LEGACY => self.cbuffer_load_legacy(r, ty, args)?,
            ops::C_BUFFER_LOAD => self.cbuffer_load(r, ty, args)?,
            ops::SAMPLE
            | ops::SAMPLE_BIAS
            | ops::SAMPLE_LEVEL
            | ops::SAMPLE_GRAD
            | ops::SAMPLE_CMP
            | ops::SAMPLE_CMP_LEVEL_ZERO
            | ops::SAMPLE_CMP_LEVEL
            | ops::SAMPLE_CMP_BIAS
            | ops::SAMPLE_CMP_GRAD => {
                if matches!(
                    op,
                    ops::SAMPLE | ops::SAMPLE_BIAS | ops::SAMPLE_CMP | ops::SAMPLE_CMP_BIAS
                ) && self.kind != ShaderKind::Pixel
                    && !self.cs_derivatives()
                {
                    return unsupported("implicit-derivative sampling outside pixel shaders");
                }
                self.sample(r, ty, op, args)?
            }
            ops::TEXTURE_GATHER | ops::TEXTURE_GATHER_CMP => self.gather(r, ty, op, args)?,
            ops::TEXTURE_GATHER_RAW if self.opts.coverage.gather_raw => {
                self.gather(r, ty, op, args)?
            }
            ops::TEXTURE_LOAD => self.texture_load(r, ty, args)?,
            ops::TEXTURE_STORE => self.texture_store(args)?,
            ops::BUFFER_LOAD | ops::RAW_BUFFER_LOAD => self.buffer_load(r, ty, op, args)?,
            ops::BUFFER_STORE | ops::RAW_BUFFER_STORE => self.buffer_store(op, args)?,
            ops::GET_DIMENSIONS => self.get_dimensions(r, ty, args)?,
            ops::CALCULATE_LOD if self.cs_derivatives() => self.cs_calculate_lod(r, ty, args)?,
            ops::CALCULATE_LOD => {
                self.need_kind(ShaderKind::Pixel, "CalculateLevelOfDetail")?;
                self.calculate_lod(r, ty, args)?
            }
            ops::ATOMIC_BIN_OP | ops::ATOMIC_COMPARE_EXCHANGE => self.atomic(r, ty, op, args)?,
            ops::CHECK_ACCESS_FULLY_MAPPED => self.assign(r, ty, "true")?,
            ops::BUFFER_UPDATE_COUNTER => self.update_counter(r, ty, args)?,
            // ---- float math ----
            ops::F_ABS => un(self, "abs")?,
            ops::SATURATE => un(self, "saturate")?,
            ops::IS_NA_N => un(self, "isnan")?,
            ops::IS_INF => un(self, "isinf")?,
            ops::IS_FINITE => un(self, "isfinite")?,
            ops::IS_NORMAL => un(self, "isnormal")?,
            // The default (fast) forms, as vmmate-dxbc translates sincos: D3D asks no more
            // of them, and precise:: range reduction cost Godot's Forward+ scene shader ~8 % of
            // its main pass on M2 (d3d12-perf2).
            ops::COS => un(self, "cos")?,
            ops::SIN => un(self, "sin")?,
            ops::TAN => un(self, "tan")?,
            ops::ACOS => un(self, "acos")?,
            ops::ASIN => un(self, "asin")?,
            ops::ATAN => un(self, "atan")?,
            ops::HCOS => un(self, "cosh")?,
            ops::HSIN => un(self, "sinh")?,
            ops::HTAN => un(self, "tanh")?,
            ops::EXP => un(self, "exp2")?,
            ops::FRC => un(self, "fract")?,
            ops::LOG => un(self, "log2")?,
            ops::SQRT => un(self, "sqrt")?,
            ops::RSQRT => un(self, "rsqrt")?,
            ops::ROUND_NE => un(self, "rint")?,
            ops::ROUND_NI => un(self, "floor")?,
            ops::ROUND_PI => un(self, "ceil")?,
            ops::ROUND_Z => un(self, "trunc")?,
            ops::F_MAX | ops::F_MIN => {
                let a = self.arg(args, 1)?;
                let b = self.arg(args, 2)?;
                let f = if op == ops::F_MAX { "fmax" } else { "fmin" };
                self.assign(r, ty, &format!("{f}({a}, {b})"))?;
            }
            ops::F_MAD => {
                let a = self.arg(args, 1)?;
                let b = self.arg(args, 2)?;
                let c = self.arg(args, 3)?;
                self.assign(r, ty, &format!("({a} * {b} + {c})"))?;
            }
            ops::FMA => {
                let a = self.arg(args, 1)?;
                let b = self.arg(args, 2)?;
                let c = self.arg(args, 3)?;
                self.assign(r, ty, &format!("fma({a}, {b}, {c})"))?;
            }
            ops::DOT2 | ops::DOT3 | ops::DOT4 => {
                let n = (op.saturating_sub(ops::DOT2) as usize).saturating_add(2);
                let t = self.msl_ty(ty)?;
                let mut a = Vec::new();
                let mut b = Vec::new();
                for i in 0..n {
                    a.push(self.arg(args, i.saturating_add(1))?);
                    b.push(self.arg(args, n.saturating_add(i).saturating_add(1))?);
                }
                self.assign(
                    r,
                    ty,
                    &format!("dot({t}{n}({}), {t}{n}({}))", a.join(", "), b.join(", ")),
                )?;
            }
            ops::DOT2_ADD_HALF => {
                let acc = self.arg(args, 1)?;
                let ax = self.arg(args, 2)?;
                let ay = self.arg(args, 3)?;
                let bx = self.arg(args, 4)?;
                let by = self.arg(args, 5)?;
                self.assign(
                    r,
                    ty,
                    &format!("({acc} + dot(float2({ax}, {ay}), float2({bx}, {by})))"),
                )?;
            }
            ops::DOT4_ADD_I8_PACKED | ops::DOT4_ADD_U8_PACKED => {
                let acc = self.arg(args, 1)?;
                let a = self.arg(args, 2)?;
                let b = self.arg(args, 3)?;
                let e = if op == ops::DOT4_ADD_I8_PACKED {
                    format!(
                        "uint(int({acc}) + int(dot(int4(as_type<char4>({a})), int4(as_type<char4>({b})))))"
                    )
                } else {
                    format!(
                        "({acc} + uint(dot(uint4(as_type<uchar4>({a})), uint4(as_type<uchar4>({b})))))"
                    )
                };
                self.assign(r, ty, &e)?;
            }
            ops::LEGACY_F32_TO_F16 => {
                let a = self.arg(args, 1)?;
                self.assign(r, ty, &format!("uint(as_type<ushort>(half({a})))"))?;
            }
            ops::LEGACY_F16_TO_F32 => {
                let a = self.arg(args, 1)?;
                self.assign(r, ty, &format!("float(as_type<half>(ushort({a})))"))?;
            }
            ops::BITCAST_I16TO_F16
            | ops::BITCAST_F16TO_I16
            | ops::BITCAST_I32TO_F32
            | ops::BITCAST_F32TO_I32
            | ops::BITCAST_I64TO_F64
            | ops::BITCAST_F64TO_I64 => {
                let a = self.arg(args, 1)?;
                let t = self.msl_ty(ty)?;
                self.assign(r, ty, &format!("as_type<{t}>({a})"))?;
            }
            // ---- integer math ----
            ops::BFREV => un(self, "reverse_bits")?,
            ops::COUNTBITS => {
                let a = self.arg(args, 1)?;
                self.assign(r, ty, &format!("uint(popcount({a}))"))?;
            }
            ops::FIRSTBIT_LO => {
                let a = self.arg(args, 1)?;
                let at = self.type_of(argv(args, 1)?)?;
                let t = self.msl_ty(at)?;
                self.assign(
                    r,
                    ty,
                    &format!("({a} == {t}(0) ? 0xFFFFFFFFu : uint(ctz({a})))"),
                )?;
            }
            ops::FIRSTBIT_HI => {
                let a = self.arg(args, 1)?;
                let at = self.type_of(argv(args, 1)?)?;
                let t = self.msl_ty(at)?;
                self.assign(
                    r,
                    ty,
                    &format!("({a} == {t}(0) ? 0xFFFFFFFFu : uint(clz({a})))"),
                )?;
            }
            ops::FIRSTBIT_S_HI => {
                let a = self.arg(args, 1)?;
                let at = self.type_of(argv(args, 1)?)?;
                let t = self.msl_ty(at)?;
                let s = self.signed_ty(at)?;
                let x = format!("({s}({a}) < 0 ? {t}(~{a}) : {a})");
                self.assign(
                    r,
                    ty,
                    &format!("({x} == {t}(0) ? 0xFFFFFFFFu : uint(clz({x})))"),
                )?;
            }
            ops::I_MAX | ops::I_MIN => {
                let a = self.arg(args, 1)?;
                let b = self.arg(args, 2)?;
                let t = self.msl_ty(ty)?;
                let s = self.signed_ty(ty)?;
                let f = if op == ops::I_MAX { "max" } else { "min" };
                self.assign(r, ty, &format!("{t}({f}({s}({a}), {s}({b})))"))?;
            }
            ops::U_MAX | ops::U_MIN => {
                let a = self.arg(args, 1)?;
                let b = self.arg(args, 2)?;
                let f = if op == ops::U_MAX { "max" } else { "min" };
                self.assign(r, ty, &format!("{f}({a}, {b})"))?;
            }
            ops::I_MUL | ops::U_MUL => {
                // { hi, lo }
                let a = self.arg(args, 1)?;
                let b = self.arg(args, 2)?;
                let (hi, lo) = if op == ops::I_MUL {
                    (
                        format!("uint(mulhi(int({a}), int({b})))"),
                        format!("{a} * {b}"),
                    )
                } else {
                    (format!("mulhi({a}, {b})"), format!("{a} * {b}"))
                };
                self.struct2(r, ty, &hi, &lo)?;
            }
            ops::U_DIV => {
                // { quotient, remainder }
                let a = self.arg(args, 1)?;
                let b = self.arg(args, 2)?;
                self.struct2(
                    r,
                    ty,
                    &format!("({b} != 0u ? {a} / {b} : 0xFFFFFFFFu)"),
                    &format!("({b} != 0u ? {a} % {b} : 0xFFFFFFFFu)"),
                )?;
            }
            ops::U_ADDC => {
                let a = self.arg(args, 1)?;
                let b = self.arg(args, 2)?;
                self.struct2(
                    r,
                    ty,
                    &format!("{a} + {b}"),
                    &format!("uint({a} + {b} < {a})"),
                )?;
            }
            ops::U_SUBB => {
                let a = self.arg(args, 1)?;
                let b = self.arg(args, 2)?;
                self.struct2(r, ty, &format!("{a} - {b}"), &format!("uint({a} < {b})"))?;
            }
            ops::I_MAD | ops::U_MAD => {
                let a = self.arg(args, 1)?;
                let b = self.arg(args, 2)?;
                let c = self.arg(args, 3)?;
                let t = self.msl_ty(ty)?;
                self.assign(r, ty, &format!("{t}({a} * {b} + {c})"))?;
            }
            ops::MSAD => {
                self.helper(H_MSAD);
                let a = self.arg(args, 1)?;
                let b = self.arg(args, 2)?;
                let c = self.arg(args, 3)?;
                self.assign(r, ty, &format!("vmm_msad({a}, {b}, {c})"))?;
            }
            ops::IBFE | ops::UBFE => {
                if self.int_width(ty) != 32 {
                    return unsupported("64-bit bitfield extract");
                }
                let (h, f) = if op == ops::IBFE {
                    (H_IBFE, "vmm_ibfe")
                } else {
                    (H_UBFE, "vmm_ubfe")
                };
                self.helper(h);
                let w = self.arg(args, 1)?;
                let o = self.arg(args, 2)?;
                let v = self.arg(args, 3)?;
                self.assign(r, ty, &format!("{f}({w}, {o}, {v})"))?;
            }
            ops::BFI => {
                if self.int_width(ty) != 32 {
                    return unsupported("64-bit bitfield insert");
                }
                self.helper(H_BFI);
                let w = self.arg(args, 1)?;
                let o = self.arg(args, 2)?;
                let v = self.arg(args, 3)?;
                let rr = self.arg(args, 4)?;
                self.assign(r, ty, &format!("vmm_bfi({w}, {o}, {v}, {rr})"))?;
            }
            ops::MAKE_DOUBLE
            | ops::SPLIT_DOUBLE
            | ops::LEGACY_DOUBLE_TO_FLOAT
            | ops::LEGACY_DOUBLE_TO_S_INT32
            | ops::LEGACY_DOUBLE_TO_U_INT32 => {
                return unsupported("double precision");
            }
            // ---- pixel ----
            ops::DISCARD => {
                self.need_kind(ShaderKind::Pixel, "discard")?;
                let c = self.arg(args, 1)?;
                self.uses_discard = true;
                self.line(&format!("if ({c}) {{ discard_fragment(); }}"));
            }
            ops::DERIV_COARSE_X | ops::DERIV_FINE_X | ops::DERIV_COARSE_Y | ops::DERIV_FINE_Y
                if self.cs_derivatives() =>
            {
                let a = self.arg(args, 1)?;
                let e = self.cs_deriv(op, &a);
                self.assign(r, ty, &e)?;
            }
            ops::DERIV_COARSE_X | ops::DERIV_FINE_X => {
                self.need_kind(ShaderKind::Pixel, "derivatives")?;
                un(self, "dfdx")?
            }
            ops::DERIV_COARSE_Y | ops::DERIV_FINE_Y => {
                self.need_kind(ShaderKind::Pixel, "derivatives")?;
                un(self, "dfdy")?
            }
            ops::COVERAGE => {
                self.need_kind(ShaderKind::Pixel, "SV_Coverage")?;
                self.io_param("uint vmm_cov [[sample_mask]]");
                self.assign(r, ty, "vmm_cov")?;
            }
            ops::SAMPLE_INDEX => {
                self.need_kind(ShaderKind::Pixel, "SV_SampleIndex")?;
                self.io_param("uint vmm_sid [[sample_id]]");
                self.assign(r, ty, "vmm_sid")?;
            }
            ops::PRIMITIVE_ID if self.tess_primitive_id().is_some() => {
                let e = self.tess_primitive_id().unwrap_or("0u");
                self.assign(r, ty, e)?;
            }
            // ---- tessellation (tess.rs) ----
            ops::STORE_PATCH_CONSTANT => {
                let id = self.arg_const(args, 1)? as u32;
                let row = match self.const_int(argv(args, 2)?) {
                    Some(x) => x as u32,
                    None => return unsupported("dynamically indexed patch constants"),
                };
                let col = self.arg_const(args, 3)? as u32;
                let v = self.arg(args, 4)?;
                let vt = self.type_of(argv(args, 4)?)?;
                self.tess_store(id, row, col, &v, vt)?;
            }
            ops::LOAD_OUTPUT_CONTROL_POINT => {
                let id = self.arg_const(args, 1)? as u32;
                let row = match self.const_int(argv(args, 2)?) {
                    Some(x) => x as u32,
                    None => return unsupported("dynamically indexed control points"),
                };
                let col = self.arg_const(args, 3)? as u32;
                let e = self.tess_load_ocp(id, row, col, argv(args, 4)?, ty)?;
                self.assign(r, ty, &e)?;
            }
            ops::LOAD_PATCH_CONSTANT => {
                let id = self.arg_const(args, 1)? as u32;
                let row = match self.const_int(argv(args, 2)?) {
                    Some(x) => x as u32,
                    None => return unsupported("dynamically indexed patch constants"),
                };
                let col = self.arg_const(args, 3)? as u32;
                let e = self.tess_load_pc(id, row, col, ty)?;
                self.assign(r, ty, &e)?;
            }
            ops::DOMAIN_LOCATION => {
                self.need_kind(ShaderKind::Domain, "SV_DomainLocation")?;
                let c = self.arg_const(args, 1)?;
                let quad = self
                    .tsm
                    .as_ref()
                    .is_some_and(|t| t.shape.domain == crate::meta::TessDomain::Quad);
                let e = match (c, quad) {
                    (0, _) => "vmm_loc.x",
                    (1, _) => "vmm_loc.y",
                    (2, false) => "vmm_loc.z",
                    (2, true) => "0.0",
                    _ => return malformed("domain location component"),
                };
                self.assign(r, ty, e)?;
            }
            ops::OUTPUT_CONTROL_POINT_ID => {
                self.need_kind(ShaderKind::Hull, "SV_OutputControlPointID")?;
                self.assign(r, ty, "vmm_i")?;
            }
            ops::PRIMITIVE_ID if self.kind == ShaderKind::Geometry => {
                self.assign(r, ty, "vmm_p.prim[vmm_k]")?;
            }
            ops::PRIMITIVE_ID => {
                self.need_kind(ShaderKind::Pixel, "SV_PrimitiveID")?;
                self.io_param("uint vmm_pid [[primitive_id]]");
                self.assign(r, ty, "vmm_pid")?;
            }
            ops::IS_HELPER_LANE => self.assign(r, ty, "simd_is_helper_thread()")?,
            ops::RENDER_TARGET_GET_SAMPLE_COUNT => {
                self.need_kind(ShaderKind::Pixel, "GetRenderTargetSampleCount")?;
                self.assign(r, ty, "uint(get_num_samples())")?;
            }
            // ---- compute ----
            ops::THREAD_ID | ops::GROUP_ID | ops::THREAD_ID_IN_GROUP => {
                if !self.compute_like() {
                    return unsupported(
                        "thread IDs outside compute, mesh and amplification shaders",
                    );
                }
                let c = self.arg_const(args, 1)?;
                if !(0..3).contains(&c) {
                    return malformed("thread ID component");
                }
                let (p, n) = match op {
                    ops::THREAD_ID => ("uint3 vmm_dtid [[thread_position_in_grid]]", "vmm_dtid"),
                    ops::GROUP_ID => ("uint3 vmm_gid [[threadgroup_position_in_grid]]", "vmm_gid"),
                    _ => (
                        "uint3 vmm_gtid [[thread_position_in_threadgroup]]",
                        "vmm_gtid",
                    ),
                };
                // (a quad remap defines vmm_gtid / vmm_dtid in the prologue, cov.rs)
                if !self.cov.remap || op == ops::GROUP_ID {
                    self.io_param(p);
                }
                self.assign(
                    r,
                    ty,
                    &format!(
                        "{n}.{}",
                        super::io::swz(u32::try_from(c).unwrap_or(u32::MAX))?
                    ),
                )?;
            }
            ops::FLATTENED_THREAD_ID_IN_GROUP => {
                if !self.compute_like() {
                    return unsupported(
                        "SV_GroupIndex outside compute, mesh and amplification shaders",
                    );
                }
                if !self.cov.remap {
                    self.io_param("uint vmm_lt [[thread_index_in_threadgroup]]");
                }
                self.assign(r, ty, "vmm_lt")?;
            }
            ops::BARRIER => {
                let mode = self.arg_const(args, 1)? as u32;
                let mut flags = Vec::new();
                if mode & 0x8 != 0 {
                    flags.push("mem_flags::mem_threadgroup");
                }
                if mode & 0x6 != 0 {
                    flags.push("mem_flags::mem_device");
                    flags.push("mem_flags::mem_texture");
                }
                let f = if flags.is_empty() {
                    "mem_flags::mem_none".to_string()
                } else {
                    flags.join(" | ")
                };
                if mode & 1 != 0 {
                    self.line(&format!("threadgroup_barrier({f});"));
                } else {
                    self.line(&format!(
                        "atomic_thread_fence({f}, memory_order_seq_cst, thread_scope_device);"
                    ));
                }
            }
            // ---- waves (SIMD-groups) ----
            // D3D excludes pixel shader helper lanes from wave operations; Metal's simd_*
            // include helper threads, so in pixel shaders they contribute identities
            ops::WAVE_IS_FIRST_LANE => {
                let e = if self.kind == ShaderKind::Pixel {
                    self.io_param("uint vmm_lane [[thread_index_in_simdgroup]]");
                    format!("(vmm_lane == {})", FIRST_LIVE)
                } else {
                    "simd_is_first()".to_string()
                };
                self.assign(r, ty, &e)?
            }
            ops::WAVE_GET_LANE_INDEX => {
                self.io_param("uint vmm_lane [[thread_index_in_simdgroup]]");
                self.assign(r, ty, "vmm_lane")?;
            }
            ops::WAVE_GET_LANE_COUNT => {
                self.io_param("uint vmm_lanes [[threads_per_simdgroup]]");
                self.assign(r, ty, "vmm_lanes")?;
            }
            ops::WAVE_ANY_TRUE => {
                let a = self.arg(args, 1)?;
                let c = self.live(&a, "false");
                self.assign(r, ty, &format!("simd_any({c})"))?;
            }
            ops::WAVE_ALL_TRUE => {
                let a = self.arg(args, 1)?;
                let c = self.live(&a, "true");
                self.assign(r, ty, &format!("simd_all({c})"))?;
            }
            ops::WAVE_ACTIVE_ALL_EQUAL => {
                let a = self.arg(args, 1)?;
                let first = self.wave_value(argv(args, 1)?, &self.first_live_shuffle(), &a)?;
                let c = self.live(&format!("({a} == {first})"), "true");
                self.assign(r, ty, &format!("simd_all({c})"))?;
            }
            ops::WAVE_ACTIVE_BALLOT => {
                let a = self.arg(args, 1)?;
                let c = self.live(&a, "false");
                let Some(rv) = r else { return Ok(()) };
                let name = self.def(rv, ty)?;
                let st = self.msl_ty(ty)?;
                self.line(&format!(
                    "{{ ulong vmm_b = ulong(simd_ballot({c})); {name} = {st}{{uint(vmm_b), uint(vmm_b >> 32), 0u, 0u}}; }}"
                ));
            }
            ops::WAVE_READ_LANE_AT => {
                let a = self.arg(args, 1)?;
                let l = self.arg(args, 2)?;
                let e = self.wave_value(
                    argv(args, 1)?,
                    &format!("simd_shuffle({{}}, ushort({l}))"),
                    &a,
                )?;
                self.assign(r, ty, &e)?;
            }
            ops::WAVE_READ_LANE_FIRST => {
                let a = self.arg(args, 1)?;
                let pat = self.first_live_shuffle();
                let e = self.wave_value(argv(args, 1)?, &pat, &a)?;
                self.assign(r, ty, &e)?;
            }
            ops::WAVE_ACTIVE_OP | ops::WAVE_PREFIX_OP => {
                let a = self.arg(args, 1)?;
                let kind = self.arg_const(args, 2)?;
                let signed = self.arg_const(args, 3)? == 0;
                let at = self.type_of(argv(args, 1)?)?;
                let t = self.msl_ty(at)?;
                let is_int = matches!(self.ty(at), Type::Int(_));
                let st = if is_int && signed && self.int_width(at) > 1 {
                    self.signed_ty(at)?
                } else {
                    t.clone()
                };
                let x = if st != t { format!("{st}({a})") } else { a };
                let f = match (op, kind) {
                    (ops::WAVE_ACTIVE_OP, 0) => "simd_sum",
                    (ops::WAVE_ACTIVE_OP, 1) => "simd_product",
                    (ops::WAVE_ACTIVE_OP, 2) => "simd_min",
                    (ops::WAVE_ACTIVE_OP, 3) => "simd_max",
                    (_, 0) => "simd_prefix_exclusive_sum",
                    (_, 1) => "simd_prefix_exclusive_product",
                    _ => return unsupported("WavePrefix min/max"),
                };
                // the operation's identity for helper lanes
                let wide = self.int_width(at) == 64;
                let ident = match (kind, wide, st.starts_with("long")) {
                    (0, ..) => format!("{st}(0)"),
                    (1, ..) => format!("{st}(1)"),
                    (2, true, true) => "long(0x7FFFFFFFFFFFFFFFl)".into(),
                    (2, true, false) => "ulong(0xFFFFFFFFFFFFFFFFul)".into(),
                    (_, true, true) => "long(-0x7FFFFFFFFFFFFFFFl - 1l)".into(),
                    (_, true, false) => "ulong(0)".into(),
                    (2, ..) => max_value(&st)?,
                    _ => min_value(&st)?,
                };
                let x = self.live_value(&x, &ident);
                if wide {
                    // Metal has no 64-bit simd reductions: sums from three 22/22/20-bit
                    // pieces (a 32-lane sum of a piece fits 32 bits; wrapping like 64-bit
                    // adds), min/max from the high words, then the low words of the lanes
                    // holding the winning high word
                    let rv = r.ok_or_else(|| crate::Error::Malformed("wave op result".into()))?;
                    let v = format!("vmm_w{rv}");
                    self.locals.push(format!("ulong {v};"));
                    self.line(&format!("{v} = as_type<ulong>({x});"));
                    let e = match (op, kind) {
                        (_, 0) => {
                            let g = if op == ops::WAVE_ACTIVE_OP {
                                "simd_sum"
                            } else {
                                "simd_prefix_exclusive_sum"
                            };
                            format!(
                                "(ulong({g}(uint({v} & 0x3FFFFFul))) + (ulong({g}(uint(({v} >> 22) & 0x3FFFFFul))) << 22) + (ulong({g}(uint({v} >> 44))) << 44))"
                            )
                        }
                        (ops::WAVE_ACTIVE_OP, 2 | 3) => {
                            let (g, lo_id) = if kind == 2 {
                                ("simd_min", "0xFFFFFFFFu")
                            } else {
                                ("simd_max", "0u")
                            };
                            let hi_t = if st.starts_with("long") {
                                "int"
                            } else {
                                "uint"
                            };
                            let h = format!("vmm_wh{rv}");
                            self.locals.push(format!("{hi_t} {h};"));
                            self.line(&format!("{h} = {g}({hi_t}({v} >> 32));"));
                            format!(
                                "((ulong(as_type<uint>({h})) << 32) | ulong({g}({hi_t}({v} >> 32) == {h} ? uint({v}) : {lo_id})))"
                            )
                        }
                        _ => return unsupported("64-bit wave products"),
                    };
                    self.assign(r, ty, &format!("as_type<{t}>({e})"))?;
                    return Ok(());
                }
                self.assign(r, ty, &format!("{t}({f}({x}))"))?;
            }
            ops::WAVE_ACTIVE_BIT => {
                let a = self.arg(args, 1)?;
                let at = self.type_of(argv(args, 1)?)?;
                let t = self.msl_ty(at)?;
                let (f, ident) = match self.arg_const(args, 2)? {
                    0 => ("simd_and", format!("{t}(~{t}(0))")),
                    1 => ("simd_or", format!("{t}(0)")),
                    2 => ("simd_xor", format!("{t}(0)")),
                    _ => return malformed("wave bit op"),
                };
                let x = self.live_value(&a, &ident);
                if self.int_width(at) == 64 {
                    // Metal has no 64-bit simd bit ops: each 32-bit word on its own
                    self.assign(
                        r,
                        ty,
                        &format!(
                            "{t}((ulong({f}(uint(ulong({x}) >> 32))) << 32) | ulong({f}(uint(ulong({x})))))"
                        ),
                    )?;
                } else {
                    self.assign(r, ty, &format!("{f}({x})"))?;
                }
            }
            ops::WAVE_ALL_BIT_COUNT => {
                let a = self.arg(args, 1)?;
                let c = self.live(&a, "false");
                self.assign(r, ty, &format!("uint(popcount(ulong(simd_ballot({c}))))"))?;
            }
            ops::WAVE_PREFIX_BIT_COUNT => {
                let a = self.arg(args, 1)?;
                let c = self.live(&a, "false");
                self.io_param("uint vmm_lane [[thread_index_in_simdgroup]]");
                self.assign(
                    r,
                    ty,
                    &format!("uint(popcount(ulong(simd_ballot({c})) & ((1ul << vmm_lane) - 1ul)))"),
                )?;
            }
            ops::QUAD_READ_LANE_AT => {
                let a = self.arg(args, 1)?;
                let l = self.arg(args, 2)?;
                let e = self.wave_value(
                    argv(args, 1)?,
                    &format!("quad_shuffle({{}}, ushort({l}))"),
                    &a,
                )?;
                self.assign(r, ty, &e)?;
            }
            ops::QUAD_OP => {
                let a = self.arg(args, 1)?;
                let x = match self.arg_const(args, 2)? {
                    0 => 1,
                    1 => 2,
                    2 => 3,
                    _ => return malformed("quad op"),
                };
                let e = self.wave_value(
                    argv(args, 1)?,
                    &format!("quad_shuffle_xor({{}}, ushort({x}))"),
                    &a,
                )?;
                self.assign(r, ty, &e)?;
            }
            // ---- SM 6.5 wave match / multi-prefix (partitioned waves, loop over the 32 lanes) ----
            ops::WAVE_MATCH => {
                let v = argv(args, 1)?;
                let a = self.arg(args, 1)?;
                let t = self.msl_ty(self.type_of(v)?)?;
                let o = self.shuffle_of(v, "vmm_o", "vmm_l")?;
                let eq = self.bits_equal(v, "vmm_x", "vmm_y")?;
                let act = self.live("true", "false");
                self.io_param("uint vmm_lane [[thread_index_in_simdgroup]]");
                let Some(rv) = r else { return Ok(()) };
                let name = self.def(rv, ty)?;
                let st = self.msl_ty(ty)?;
                self.line(&format!(
                    "{{ {t} vmm_x = {a}; {t} vmm_o = vmm_x; ulong vmm_m = 0ul; \
                     for (ushort vmm_l = 0; vmm_l < 32; vmm_l++) {{ {t} vmm_y = {o}; \
                     if ({eq}) vmm_m |= 1ul << vmm_l; }} \
                     vmm_m &= ulong(simd_ballot({act})); \
                     {name} = {st}{{uint(vmm_m), uint(vmm_m >> 32), 0u, 0u}}; }}"
                ));
            }
            ops::WAVE_MULTI_PREFIX_OP => {
                let v = argv(args, 1)?;
                let a = self.arg(args, 1)?;
                let at = self.type_of(v)?;
                let t = self.msl_ty(at)?;
                let mask = self.mask64(args)?;
                let kind = self.arg_const(args, 6)?;
                let is_float = matches!(self.ty(self.m.scalar(at)), Type::Float | Type::Half);
                let (ident, comb) = match kind {
                    0 => (format!("{t}(0)"), "vmm_acc + vmm_y"),
                    1 if !is_float => (format!("{t}(~{t}(0))"), "vmm_acc & vmm_y"),
                    2 if !is_float => (format!("{t}(0)"), "vmm_acc | vmm_y"),
                    3 if !is_float => (format!("{t}(0)"), "vmm_acc ^ vmm_y"),
                    4 => (format!("{t}(1)"), "vmm_acc * vmm_y"),
                    _ => return malformed("wave multi-prefix op"),
                };
                if self.int_width(at) == 1 {
                    return unsupported("WaveMultiPrefix of booleans");
                }
                let o = self.shuffle_of(v, "vmm_o", "vmm_l")?;
                let act = self.live("true", "false");
                self.io_param("uint vmm_lane [[thread_index_in_simdgroup]]");
                let Some(rv) = r else { return Ok(()) };
                let name = self.def(rv, ty)?;
                self.line(&format!(
                    "{{ {t} vmm_o = {a}; ulong vmm_k = {mask} & ulong(simd_ballot({act})) \
                     & ((1ul << vmm_lane) - 1ul); {t} vmm_acc = {ident}; \
                     for (ushort vmm_l = 0; vmm_l < 32; vmm_l++) {{ {t} vmm_y = {o}; \
                     if (((vmm_k >> vmm_l) & 1ul) != 0ul) vmm_acc = {t}({comb}); }} \
                     {name} = vmm_acc; }}"
                ));
            }
            ops::WAVE_MULTI_PREFIX_BIT_COUNT => {
                let a = self.arg(args, 1)?;
                let c = self.live(&a, "false");
                let mask = self.mask64(args)?;
                self.io_param("uint vmm_lane [[thread_index_in_simdgroup]]");
                self.assign(
                    r,
                    ty,
                    &format!(
                        "uint(popcount(ulong(simd_ballot({c})) & {mask} & ((1ul << vmm_lane) - 1ul)))"
                    ),
                )?;
            }
            // ---- SM 6.6 pack / unpack ----
            ops::UNPACK4X8 => {
                let signed = self.arg_const(args, 1)? != 0;
                let pk = self.arg(args, 2)?;
                let Some(rv) = r else { return Ok(()) };
                let Type::Struct { elems, .. } = self.ty(ty).clone() else {
                    return malformed("Unpack4x8 result");
                };
                let et = self.msl_ty(
                    *elems
                        .first()
                        .ok_or_else(|| Error::Malformed("Unpack4x8".into()))?,
                )?;
                let name = self.def(rv, ty)?;
                let st = self.msl_ty(ty)?;
                let part = |k: u32, shift: u32| {
                    if signed {
                        format!("{et}(int(as_type<char4>(uint({pk}))[{k}]))")
                    } else {
                        format!("{et}((uint({pk}) >> {shift}u) & 0xFFu)")
                    }
                };
                self.line(&format!(
                    "{name} = {st}{{{}, {}, {}, {}}};",
                    part(0, 0),
                    part(1, 8),
                    part(2, 16),
                    part(3, 24)
                ));
            }
            ops::PACK4X8 => {
                let mode = self.arg_const(args, 1)?;
                let at = self.type_of(argv(args, 2)?)?;
                let st = self.signed_ty(at)?;
                let mut e = String::from("(");
                for (i, shift) in [(2, ""), (3, " << 8u"), (4, " << 16u"), (5, " << 24u")] {
                    let x = format!("int({st}({}))", self.arg(args, i)?);
                    let c = match mode {
                        0 => format!("(uint({x}) & 0xFFu)"),
                        1 => format!("uint(clamp({x}, 0, 255))"),
                        2 => format!("(uint(clamp({x}, -128, 127)) & 0xFFu)"),
                        _ => return malformed("Pack4x8 mode"),
                    };
                    if i > 2 {
                        e.push_str(" | ");
                    }
                    e.push_str(&format!("({c}{shift})"));
                }
                e.push(')');
                self.assign(r, ty, &e)?;
            }
            // ---- sample positions (D3D's standard patterns; Metal's 2x / 4x defaults match) ----
            ops::TEXTURE2_DMS_GET_SAMPLE_POSITION => {
                let h = self.handle(argv(args, 1)?)?;
                let i = self.arg(args, 2)?;
                self.helper(H_SAMPLE_POS);
                let Some(rv) = r else { return Ok(()) };
                let name = self.def(rv, ty)?;
                let st = self.msl_ty(ty)?;
                self.line(&format!(
                    "{{ float2 vmm_p = vmm_sample_pos({}.get_num_samples(), uint({i})); \
                     {name} = {st}{{vmm_p.x, vmm_p.y}}; }}",
                    h.expr
                ));
            }
            ops::RENDER_TARGET_GET_SAMPLE_POSITION => {
                self.need_kind(ShaderKind::Pixel, "GetRenderTargetSamplePosition")?;
                let i = self.arg(args, 1)?;
                self.helper(H_SAMPLE_POS);
                let Some(rv) = r else { return Ok(()) };
                let name = self.def(rv, ty)?;
                let st = self.msl_ty(ty)?;
                self.line(&format!(
                    "{{ float2 vmm_p = vmm_sample_pos(get_num_samples(), uint({i})); \
                     {name} = {st}{{vmm_p.x, vmm_p.y}}; }}"
                ));
            }
            ops::VIEW_ID if self.opts.coverage.view_id_zero => self.assign(r, ty, "0u")?,
            ops::VIEW_ID => return unsupported("SV_ViewID"),
            ops::QUAD_VOTE if self.opts.coverage.quad_vote => self.quad_vote(r, ty, args)?,
            // ---- mesh and amplification ----
            ops::SET_MESH_OUTPUT_COUNTS => {
                self.need_kind(ShaderKind::Mesh, "SetMeshOutputCounts")?;
                let (_, maxv, maxp) = self
                    .io
                    .mesh
                    .ok_or_else(|| Error::Malformed("mesh state".into()))?;
                let v = self.arg(args, 1)?;
                let p = self.arg(args, 2)?;
                self.line(&format!(
                    "vmm_mcount[0] = min(uint({v}), {maxv}u); vmm_mcount[1] = min(uint({p}), {maxp}u);"
                ));
            }
            ops::EMIT_INDICES => {
                self.need_kind(ShaderKind::Mesh, "SetMeshOutputCounts")?;
                let (per, maxv, maxp) = self
                    .io
                    .mesh
                    .ok_or_else(|| Error::Malformed("mesh state".into()))?;
                let p = self.arg(args, 1)?;
                let mut set = String::new();
                for k in 0..per as usize {
                    let v = self.arg(args, k.saturating_add(2))?;
                    set.push_str(&format!(
                        " vmm_mesh.set_index(uint({p}) * {per}u + {k}u, uchar(min(uint({v}), {}u)));",
                        maxv.saturating_sub(1)
                    ));
                }
                self.line(&format!("if (uint({p}) < {maxp}u) {{{set} }}"));
            }
            ops::STORE_VERTEX_OUTPUT | ops::STORE_PRIMITIVE_OUTPUT => {
                self.need_kind(ShaderKind::Mesh, "mesh outputs")?;
                let id = self.arg_const(args, 1)? as u32;
                let row = match self.const_int(argv(args, 2)?) {
                    Some(x) => x as u32,
                    None => return unsupported("dynamically indexed mesh outputs"),
                };
                let col = self.arg_const(args, 3)? as u32;
                let v = self.arg(args, 4)?;
                let i = self.arg(args, 5)?;
                self.store_mesh_output(op == ops::STORE_PRIMITIVE_OUTPUT, id, row, col, &v, &i)?;
            }
            ops::GET_MESH_PAYLOAD => {
                self.need_kind(ShaderKind::Mesh, "GetMeshPayload")?;
                let r = r.ok_or_else(|| Error::Malformed("payload result".into()))?;
                let pointee = self
                    .m
                    .pointee(ty)
                    .ok_or_else(|| Error::Malformed("payload type".into()))?;
                let st = self.msl_ty(pointee)?;
                self.note_payload(pointee)?;
                self.io_param(&format!("const object_data {st} &vmm_payload [[payload]]"));
                self.ptrs.insert(
                    r,
                    super::Ptr {
                        lv: "vmm_payload".into(),
                        ty: pointee,
                        space: 7,
                        atomic: false,
                        decl_ty: None,
                    },
                );
            }
            ops::DISPATCH_MESH => {
                self.need_kind(ShaderKind::Amplification, "DispatchMesh")?;
                let x = self.arg(args, 1)?;
                let y = self.arg(args, 2)?;
                let z = self.arg(args, 3)?;
                let p = self.ptr(argv(args, 4)?)?;
                let st = self.msl_ty(p.ty)?;
                self.note_payload(p.ty)?;
                self.io_param(&format!("object_data {st} &vmm_payload_out [[payload]]"));
                // every thread reaches this barrier: `check_dispatch_mesh` placed the call in
                // the shader's uniform top-level code, once
                self.line("threadgroup_barrier(mem_flags::mem_threadgroup);");
                // D3D limits: 65535 groups per dimension, 2^22 in all; a larger grid launches
                // nothing (D3D leaves it undefined)
                self.line(&format!(
                    "if (vmm_lt == 0u) {{ uint3 vmm_dm = min(uint3(uint({x}), uint({y}), uint({z})), uint3(65535u)); if (ulong(vmm_dm.x) * ulong(vmm_dm.y) * ulong(vmm_dm.z) > 4194304ul) {{ vmm_dm = uint3(0u); }} vmm_payload_out = {}; vmm_mgp.set_threadgroups_per_grid(vmm_dm); }}",
                    p.lv
                ));
            }
            ops::EVAL_CENTROID | ops::EVAL_SAMPLE_INDEX | ops::EVAL_SNAPPED => {
                return unsupported("pull-model attribute evaluation");
            }
            ops::ATTRIBUTE_AT_VERTEX
                if self.opts.coverage.per_vertex && self.kind == ShaderKind::Pixel =>
            {
                self.attribute_at_vertex(r, ty, args)?
            }
            ops::ATTRIBUTE_AT_VERTEX => return unsupported("GetAttributeAtVertex"),
            o => return unsupported(format!("dx.op.{} ({o})", ops::name(o))),
        }
        Ok(())
    }

    /// A boolean wave input with pixel shader helper lanes forced to `helper_value`.
    fn live(&self, c: &str, helper_value: &str) -> String {
        if self.kind == ShaderKind::Pixel {
            format!("(simd_is_helper_thread() ? {helper_value} : bool({c}))")
        } else {
            c.to_string()
        }
    }

    /// A wave input value with pixel shader helper lanes replaced by the identity.
    fn live_value(&self, x: &str, ident: &str) -> String {
        if self.kind == ShaderKind::Pixel {
            format!("(simd_is_helper_thread() ? {ident} : {x})")
        } else {
            x.to_string()
        }
    }

    /// The shuffle pattern reading the first live (non-helper) lane's value.
    fn first_live_shuffle(&self) -> String {
        if self.kind == ShaderKind::Pixel {
            format!("simd_shuffle({{}}, ushort({FIRST_LIVE}))")
        } else {
            "simd_broadcast_first({})".to_string()
        }
    }

    /// `simd_shuffle(a, lane)` for any scalar the translator emits: bools through uint, 64-bit
    /// integers as two 32-bit halves.
    fn shuffle_of(&mut self, v: ValueId, a: &str, lane: &str) -> Result<String> {
        let t = self.type_of(v)?;
        Ok(match self.int_width(t) {
            1 => format!("(simd_shuffle(uint({a}), {lane}) != 0u)"),
            64 => format!(
                "as_type<ulong>(uint2(simd_shuffle(uint({a}), {lane}), simd_shuffle(uint({a} >> 32), {lane})))"
            ),
            _ => format!("simd_shuffle({a}, {lane})"),
        })
    }

    /// Bitwise equality of two values of `v`'s type (WaveMatch compares bits: NaN matches NaN).
    fn bits_equal(&mut self, v: ValueId, x: &str, y: &str) -> Result<String> {
        let t = self.type_of(v)?;
        Ok(match self.ty(self.m.scalar(t)) {
            Type::Float => format!("as_type<uint>({x}) == as_type<uint>({y})"),
            Type::Half => format!("as_type<ushort>({x}) == as_type<ushort>({y})"),
            _ => format!("{x} == {y}"),
        })
    }

    /// A 128-bit lane mask (4 x i32 operands at 2-5) as the 32 lanes' ulong (words 0, 1).
    fn mask64(&mut self, args: &[ValueId]) -> Result<String> {
        let lo = self.arg(args, 2)?;
        let hi = self.arg(args, 3)?;
        Ok(format!("(ulong(uint({lo})) | (ulong(uint({hi})) << 32))"))
    }

    /// A SIMD shuffle of a value; bools go through uint (Metal shuffles take no bools).
    fn wave_value(&mut self, v: ValueId, pattern: &str, a: &str) -> Result<String> {
        let t = self.type_of(v)?;
        if self.int_width(t) == 1 {
            Ok(format!(
                "({} != 0u)",
                pattern.replace("{}", &format!("uint({a})"))
            ))
        } else {
            Ok(pattern.replace("{}", a))
        }
    }
}
