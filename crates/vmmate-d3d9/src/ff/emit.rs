//! Small helpers over vmmate-dxbc's assembler shared by the generators.

use super::d3d::fog;
use vmmate_dxbc::asm::{Asm, Opnd, r, rs};
use vmmate_dxbc::opcodes::reg;

/// Instruction control bit: saturate the result.
pub const SAT: u32 = 4;
/// Instruction control bit of conditionals (discard, if): test nonzero.
pub const NZ: u32 = 0x80;

/// A replicated float immediate.
pub fn f1(x: f32) -> Opnd {
    Opnd::immf([x; 4])
}

pub fn f4(v: [f32; 4]) -> Opnd {
    Opnd::immf(v)
}

/// The fog factor f of depth `d` for D3DFOGMODE `mode` (EXP, EXP2 or LINEAR) into `t.x`,
/// clamped to 0 to 1 (docs/specs/d3d9-tables.md FG-3), with `params(swizzle)` reading the
/// fog registers of [`super::fog_params`] (start, end, density, 1 / (end - start)). `pixel`:
/// pixel fog, else vertex fog (they differ in FG-3a). `t.y` and `t.z` are scratch; `d` may be
/// `t.w`.
pub fn fog_factor(
    a: &mut Asm,
    mode: u32,
    pixel: bool,
    d: Opnd,
    params: &dyn Fn(&str) -> Opnd,
    t: u32,
) {
    if mode == fog::LINEAR {
        // FG-3a: with end = start the last register is 0, so vertex fog gives f = 0 at every
        // depth
        a.ins("add", &[r(t, "x"), params("y"), d.clone().negate()])
            .insc("mul", SAT, &[r(t, "x"), rs(t, "x"), params("w")]);
        if !pixel {
            return;
        }
        // FG-3a: pixel fog gives 1 below start and 0 above it (at start: NEEDS-SOURCE, retained 0)
        a.ins("lt", &[r(t, "y"), d, params("x")])
            .ins("movc", &[r(t, "y"), rs(t, "y"), f1(1.0), f1(0.0)])
            .ins("eq", &[r(t, "z"), params("w"), f1(0.0)])
            .ins("movc", &[r(t, "x"), rs(t, "z"), rs(t, "y"), rs(t, "x")]);
        return;
    }
    // EXP: 1 / e^(d density); EXP2: 1 / e^((d density)^2), as 2^(-x log2 e)
    a.ins("mul", &[r(t, "x"), d, params("z")]);
    if mode == fog::EXP2 {
        a.ins("mul", &[r(t, "x"), rs(t, "x"), rs(t, "x")]);
    }
    a.ins(
        "mul",
        &[r(t, "x"), rs(t, "x"), f1(-std::f32::consts::LOG2_E)],
    )
    .insc("exp", SAT, &[r(t, "x"), rs(t, "x")]);
}

pub fn dcl_temps(a: &mut Asm, n: u32) {
    a.full("dcl_temps", 0, &[], &[], &[n]);
}

/// dcl_constant_buffer cb{slot}[size], immediate indexed.
pub fn dcl_cb(a: &mut Asm, slot: u32, size: u32) {
    a.ins(
        "dcl_constant_buffer",
        &[Opnd::src(reg::CONSTANT_BUFFER, &[slot, size], "xyzw")],
    );
}

pub fn dcl_input(a: &mut Asm, r: u32) {
    a.ins("dcl_input", &[Opnd::dst(reg::INPUT, &[r], "xyzw")]);
}

/// Pixel input with a D3D10_SB_INTERPOLATION_MODE (1 constant, 2 linear, 4 linear
/// noperspective).
pub fn dcl_input_ps(a: &mut Asm, mode: u32, r: u32) {
    a.insc("dcl_input_ps", mode, &[Opnd::dst(reg::INPUT, &[r], "xyzw")]);
}

pub fn dcl_input_ps_position(a: &mut Asm, r: u32) {
    a.full(
        "dcl_input_ps_siv",
        4,
        &[],
        &[Opnd::dst(reg::INPUT, &[r], "xyzw")],
        &[1],
    );
}

pub fn dcl_output(a: &mut Asm, r: u32) {
    a.ins("dcl_output", &[Opnd::dst(reg::OUTPUT, &[r], "xyzw")]);
}

pub fn dcl_output_position(a: &mut Asm, r: u32) {
    a.full(
        "dcl_output_siv",
        0,
        &[],
        &[Opnd::dst(reg::OUTPUT, &[r], "xyzw")],
        &[1],
    );
}

/// D3D10_SB_RESOURCE_DIMENSION of a sampler dimension.
pub fn resource_dim(d: crate::abi::SamplerDim) -> u32 {
    match d {
        crate::abi::SamplerDim::Cube => 6,
        crate::abi::SamplerDim::Volume => 5,
        _ => 3,
    }
}

/// dcl_resource t{n} (float return type) + dcl_sampler s{n}.
pub fn dcl_texture(a: &mut Asm, n: u32, d: crate::abi::SamplerDim) {
    a.full(
        "dcl_resource",
        resource_dim(d),
        &[],
        &[Opnd::bare(reg::RESOURCE, &[n])],
        &[0x5555],
    );
    a.full(
        "dcl_sampler",
        0,
        &[],
        &[Opnd::bare(reg::SAMPLER, &[n])],
        &[],
    );
}

/// The sampler operand of a sample instruction.
pub fn sampler(n: u32) -> Opnd {
    Opnd::src(reg::SAMPLER, &[n], "x")
}
