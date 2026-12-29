//! One synthetic shader per SM4/SM5 opcode, for the coverage report: every regular
//! instruction is placed in a minimal shader of a stage where it is legal, with the
//! declarations its operands need.

use vmmate_dxbc::ShaderKind::{self, Compute, Geometry, Pixel};
use vmmate_dxbc::asm::*;
use vmmate_dxbc::opcodes::{OpInfo, reg};

/// D3D10_SB_RESOURCE_DIMENSION values.
pub mod dim {
    pub const BUFFER: u32 = 1;
    pub const TEX1D: u32 = 2;
    pub const TEX2D: u32 = 3;
    pub const TEX2DMS: u32 = 4;
    pub const TEX3D: u32 = 5;
    pub const CUBE: u32 = 6;
    pub const TEX1DARRAY: u32 = 7;
    pub const TEX2DARRAY: u32 = 8;
    pub const TEX2DMSARRAY: u32 = 9;
    pub const CUBEARRAY: u32 = 10;
}

/// Return type word: 5 = float, 4 = uint, 3 = sint in each 4-bit lane.
pub const RET_FLOAT: u32 = 0x5555;
pub const RET_UINT: u32 = 0x4444;
pub const RET_SINT: u32 = 0x3333;

pub fn dcl_tex(a: &mut Asm, t: u32, dim: u32, ret: u32) {
    a.full(
        "dcl_resource",
        dim,
        &[],
        &[Opnd::bare(reg::RESOURCE, &[t])],
        &[ret],
    );
}

pub fn dcl_sampler(a: &mut Asm, s: u32, comparison: bool) {
    a.full(
        "dcl_sampler",
        u32::from(comparison),
        &[],
        &[Opnd::bare(reg::SAMPLER, &[s])],
        &[],
    );
}

pub fn dcl_raw(a: &mut Asm, t: u32) {
    a.ins("dcl_resource_raw", &[Opnd::bare(reg::RESOURCE, &[t])]);
}

pub fn dcl_structured(a: &mut Asm, t: u32, stride: u32) {
    a.full(
        "dcl_resource_structured",
        0,
        &[],
        &[Opnd::bare(reg::RESOURCE, &[t])],
        &[stride],
    );
}

pub fn dcl_uav_typed(a: &mut Asm, n: u32, dim: u32, ret: u32) {
    a.full(
        "dcl_unordered_access_view_typed",
        dim,
        &[],
        &[Opnd::bare(reg::UNORDERED_ACCESS_VIEW, &[n])],
        &[ret],
    );
}

pub fn dcl_uav_raw(a: &mut Asm, n: u32) {
    a.ins(
        "dcl_unordered_access_view_raw",
        &[Opnd::bare(reg::UNORDERED_ACCESS_VIEW, &[n])],
    );
}

pub fn dcl_uav_structured(a: &mut Asm, n: u32, stride: u32) {
    a.full(
        "dcl_unordered_access_view_structured",
        0,
        &[],
        &[Opnd::bare(reg::UNORDERED_ACCESS_VIEW, &[n])],
        &[stride],
    );
}

pub fn dcl_tgsm_raw(a: &mut Asm, n: u32, bytes: u32) {
    a.full(
        "dcl_thread_group_shared_memory_raw",
        0,
        &[],
        &[Opnd::bare(reg::THREAD_GROUP_SHARED_MEMORY, &[n])],
        &[bytes],
    );
}

pub fn dcl_tgsm_structured(a: &mut Asm, n: u32, stride: u32, count: u32) {
    a.full(
        "dcl_thread_group_shared_memory_structured",
        0,
        &[],
        &[Opnd::bare(reg::THREAD_GROUP_SHARED_MEMORY, &[n])],
        &[stride, count],
    );
}

pub fn dcl_thread_group(a: &mut Asm, x: u32, y: u32, z: u32) {
    a.full("dcl_thread_group", 0, &[], &[], &[x, y, z]);
}

/// How an opcode is covered by the probe.
pub enum Probe {
    /// A shader containing the instruction.
    Shader(Vec<u8>),
    /// Not a standalone instruction (declaration, phase marker, custom data): covered
    /// by declaration handling, with a note.
    Declaration(&'static str),
}

fn res(n: u32) -> Opnd {
    t(n, "xyzw")
}
fn samp(n: u32) -> Opnd {
    Opnd::src(reg::SAMPLER, &[n], "x")
}
fn x(i: u32) -> Opnd {
    Opnd::sel1(reg::TEMP, &[i], "x")
}
fn uav(n: u32) -> Opnd {
    u(n, "xyzw")
}

/// The probe shader for `op`.
pub fn probe(op: &OpInfo) -> Probe {
    let name = op.name;
    if name.starts_with("dcl_") {
        return Probe::Declaration("declaration");
    }
    if name.starts_with("hs_") {
        return Probe::Declaration("hull shader phase marker");
    }
    if name == "customdata" {
        return Probe::Declaration("custom data (immediate constant buffer)");
    }
    let kind: ShaderKind = match name {
        "emit" | "cut" | "emit_stream" | "cut_stream" => Geometry,
        "sync" => Compute,
        n if n.contains("atomic") => Compute,
        _ => Pixel,
    };
    let mut a = Asm::new(kind, 5, 0);
    a.full("dcl_temps", 0, &[], &[], &[8]);
    if kind == Compute {
        dcl_thread_group(&mut a, 1, 1, 1);
    }
    let two = |a: &mut Asm| {
        dcl_tex(a, 0, dim::TEX2D, RET_FLOAT);
        dcl_sampler(a, 0, false);
    };
    let cmp = |a: &mut Asm| {
        dcl_tex(a, 0, dim::TEX2D, RET_FLOAT);
        dcl_sampler(a, 0, true);
    };
    let ms = |a: &mut Asm| dcl_tex(a, 1, dim::TEX2DMS, RET_FLOAT);
    let d = || r(0, "xyzw");
    let d1 = || r(0, "x");
    let s = |i: u32| rs(i, "xyzw");
    let body: Vec<Opnd> = match name {
        "sample" | "lod" | "gather4" => {
            two(&mut a);
            vec![d(), s(1), res(0), samp(0)]
        }
        "sample_l" | "sample_b" => {
            two(&mut a);
            vec![d(), s(1), res(0), samp(0), x(2)]
        }
        "sample_d" => {
            two(&mut a);
            vec![d(), s(1), res(0), samp(0), s(2), s(3)]
        }
        "sample_c" | "sample_c_lz" | "gather4_c" => {
            cmp(&mut a);
            vec![d(), s(1), t(0, "x"), samp(0), x(2)]
        }
        "gather4_po" => {
            two(&mut a);
            vec![d(), s(1), s(2), res(0), samp(0)]
        }
        "gather4_po_c" => {
            cmp(&mut a);
            vec![d(), s(1), s(2), t(0, "x"), samp(0), x(3)]
        }
        "ld" | "resinfo" => {
            dcl_tex(&mut a, 0, dim::TEX2D, RET_FLOAT);
            if name == "ld" {
                vec![d(), s(1), res(0)]
            } else {
                vec![d(), x(1), res(0)]
            }
        }
        "ld_ms" => {
            ms(&mut a);
            vec![d(), s(1), res(1), x(2)]
        }
        "sample_info" => {
            ms(&mut a);
            vec![d(), res(1)]
        }
        "sample_pos" => {
            ms(&mut a);
            vec![d(), res(1), x(1)]
        }
        "bufinfo" => {
            dcl_tex(&mut a, 2, dim::BUFFER, RET_FLOAT);
            vec![d(), res(2)]
        }
        "ld_raw" => {
            dcl_raw(&mut a, 3);
            vec![d(), x(1), res(3)]
        }
        "ld_structured" => {
            dcl_structured(&mut a, 4, 16);
            vec![d(), x(1), x(2), res(4)]
        }
        "ld_uav_typed" => {
            dcl_uav_typed(&mut a, 0, dim::TEX2D, RET_FLOAT);
            vec![
                d(),
                s(1),
                Opnd::src(reg::UNORDERED_ACCESS_VIEW, &[0], "xyzw"),
            ]
        }
        "store_uav_typed" => {
            dcl_uav_typed(&mut a, 0, dim::TEX2D, RET_FLOAT);
            vec![uav(0), s(1), s(2)]
        }
        "store_raw" => {
            dcl_uav_raw(&mut a, 1);
            vec![uav(1), x(1), s(2)]
        }
        "store_structured" => {
            dcl_uav_structured(&mut a, 2, 16);
            vec![uav(2), x(1), x(2), s(3)]
        }
        "atomic_cmp_store" => {
            dcl_uav_raw(&mut a, 1);
            vec![u(1, "x"), x(1), x(2), x(3)]
        }
        n if n.starts_with("atomic_") => {
            dcl_uav_raw(&mut a, 1);
            vec![u(1, "x"), x(1), x(2)]
        }
        "imm_atomic_alloc" | "imm_atomic_consume" => {
            dcl_uav_structured(&mut a, 2, 4);
            vec![d1(), u(2, "x")]
        }
        "imm_atomic_cmp_exch" => {
            dcl_uav_raw(&mut a, 1);
            vec![d1(), u(1, "x"), x(1), x(2), x(3)]
        }
        n if n.starts_with("imm_atomic_") => {
            dcl_uav_raw(&mut a, 1);
            vec![d1(), u(1, "x"), x(1), x(2)]
        }
        "eval_centroid" => vec![d(), v(1, "xyzw")],
        "eval_sample_index" => vec![d(), v(1, "xyzw"), x(1)],
        "label" | "interface_call" => vec![Opnd::bare(0x0a, &[0])],
        "emit_stream" | "cut_stream" | "dcl_stream" => {
            vec![Opnd::bare(reg::STREAM, &[0])]
        }
        "switch" => vec![x(1)],
        "case" => vec![Opnd::imm1(1)],
        "if" | "breakc" | "continuec" | "retc" | "discard" => vec![x(1)],
        n if n.ends_with("_feedback") || n == "check_access_fully_mapped" => {
            // SM5.1 residency-feedback variants: status in the second destination
            two(&mut a);
            let mut v = vec![d(), r(1, "x")];
            v.extend((0..op.src).map(|i| s(i as u32 + 2)));
            v.truncate((op.dst + op.src) as usize);
            v
        }
        _ => {
            let mut v: Vec<Opnd> = (0..op.dst).map(|i| r(i as u32, "xyzw")).collect();
            v.extend((0..op.src).map(|i| s(i as u32 + 2)));
            v
        }
    };
    // control flow needs its structure to be well formed
    let controls = if matches!(name, "if" | "breakc" | "continuec" | "retc" | "discard") {
        0x80
    } else {
        0
    };
    match name {
        "break" | "breakc" | "continue" | "continuec" => {
            a.ins("loop", &[]);
            a.insc(name, controls, &body);
            a.ins("endloop", &[]);
        }
        "endloop" => {
            a.ins("loop", &[]).ins("break", &[]).ins("endloop", &[]);
        }
        "loop" => {
            a.ins("loop", &[]).ins("break", &[]).ins("endloop", &[]);
        }
        "if" | "else" | "endif" => {
            a.insc("if", 0x80, &[x(1)]);
            a.ins("mov", &[r(0, "x"), Opnd::imm1(1)]);
            a.ins("else", &[]);
            a.ins("mov", &[r(0, "x"), Opnd::imm1(2)]);
            a.ins("endif", &[]);
        }
        "switch" | "case" | "default" | "endswitch" => {
            a.ins("switch", &[x(1)]);
            a.ins("case", &[Opnd::imm1(1)]);
            a.ins("mov", &[r(0, "x"), Opnd::imm1(1)]);
            a.ins("break", &[]);
            a.ins("default", &[]);
            a.ins("mov", &[r(0, "x"), Opnd::imm1(2)]);
            a.ins("break", &[]);
            a.ins("endswitch", &[]);
        }
        _ => {
            a.insc(name, controls, &body);
        }
    }
    let outs = match kind {
        Pixel => vec![Sig::f("SV_Target", 0, 0, 0, 0xf)],
        Geometry => vec![Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
        _ => vec![],
    };
    if kind == Pixel {
        a.ins("mov", &[o(0, "xyzw"), rs(0, "xyzw")]);
    }
    a.ins("ret", &[]);
    let ins = match kind {
        Pixel => vec![
            Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
            Sig::f("TEXCOORD", 0, 0, 1, 0xf),
        ],
        _ => vec![],
    };
    Probe::Shader(shader(&ins, &outs, &a))
}
