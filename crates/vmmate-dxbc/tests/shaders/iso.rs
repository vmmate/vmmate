//! Isoline tessellation stages (hand-assembled): a pass-through vertex shader, an isoline
//! hull shader and domain shader (tests/isoline.rs, the fuzz seeds).

use vmmate_dxbc::ShaderKind::{Domain, Hull, Vertex};
use vmmate_dxbc::asm::*;
use vmmate_dxbc::opcodes::reg;

/// D3D_NAME_FINAL_LINE_DETAIL_TESSFACTOR, D3D_NAME_FINAL_LINE_DENSITY_TESSFACTOR.
const LINE_DETAIL: u32 = 15;
const LINE_DENSITY: u32 = 16;

fn pos() -> Sig<'static> {
    Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)
}

pub fn vs() -> Vec<u8> {
    let mut a = Asm::new(Vertex, 5, 0);
    a.ins("mov", &[o(0, "xyzw"), v(0, "xyzw")]).ins("ret", &[]);
    shader(&[Sig::f("POSITION", 0, 0, 0, 0xf)], &[pos()], &a)
}

fn pcsg() -> Vec<u8> {
    signature(&[
        Sig::f("SV_TessFactor", 0, LINE_DETAIL, 0, 0x1),
        Sig::f("SV_TessFactor", 1, LINE_DENSITY, 1, 0x1),
    ])
}

/// An isoline hull shader: 4 points passed through, detail = cb0[0].x, density = cb0[0].y.
pub fn hs(domain: u32, output: u32, partitioning: u32, maxf: f32) -> Vec<u8> {
    let mut a = Asm::new(Hull, 5, 0);
    a.ins("hs_decls", &[])
        .insc("dcl_input_control_point_count", 4, &[])
        .insc("dcl_output_control_point_count", 4, &[])
        .insc("dcl_tess_domain", domain, &[])
        .insc("dcl_tess_partitioning", partitioning, &[])
        .insc("dcl_tess_output_primitive", output, &[])
        .full("dcl_hs_max_tessfactor", 0, &[], &[], &[maxf.to_bits()]);
    super::dcl_cb(&mut a, 0, 1);
    for (reg_o, lane) in [(0, "x"), (1, "y")] {
        a.ins("hs_fork_phase", &[])
            .full(
                "dcl_output_siv",
                0,
                &[],
                &[o(reg_o, "x")],
                &[if reg_o == 0 {
                    LINE_DETAIL
                } else {
                    LINE_DENSITY
                }],
            )
            .ins("mov", &[o(reg_o, "x"), cb(0, 0, lane)])
            .ins("ret", &[]);
    }
    container(&[
        (b"ISGN", signature(&[pos()])),
        (b"OSGN", signature(&[pos()])),
        (b"PCSG", pcsg()),
        (b"SHEX", a.program()),
    ])
}

/// An isoline domain shader: SV_Position = control point 0 + (u, v, 0, 0); TEXCOORD0.x =
/// the line density factor (vpc1.x).
pub fn ds(domain: u32) -> Vec<u8> {
    let mut a = Asm::new(Domain, 5, 0);
    a.insc("dcl_input_control_point_count", 4, &[])
        .insc("dcl_tess_domain", domain, &[]);
    super::temps(&mut a, 1);
    a.ins(
        "add",
        &[
            o(0, "xy"),
            Opnd::src(reg::INPUT_CONTROL_POINT, &[0, 0], "xyxx"),
            Opnd::src(reg::INPUT_DOMAIN_POINT, &[], "xyxx"),
        ],
    )
    .ins(
        "mov",
        &[
            o(0, "zw"),
            Opnd::src(reg::INPUT_CONTROL_POINT, &[0, 0], "xxzw"),
        ],
    )
    .ins(
        "mov",
        &[o(1, "x"), Opnd::sel1(reg::INPUT_PATCH_CONSTANT, &[1], "x")],
    )
    .ins("ret", &[]);
    container(&[
        (b"ISGN", signature(&[pos()])),
        (b"PCSG", pcsg()),
        (
            b"OSGN",
            signature(&[pos(), Sig::f("TEXCOORD", 0, 0, 1, 0x1)]),
        ),
        (b"SHEX", a.program()),
    ])
}
