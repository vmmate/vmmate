//! Integer / bit / conversion / control-flow cases with exact D3D results. Each case
//! is a pixel shader computing r0.xy (raw bits) from cb0[0..3] (A, B, C); the shader
//! writes (lo16(r0.x), hi16(r0.x), lo16(r0.y), hi16(r0.y)) as floats so any 32-bit
//! pattern survives a float render target exactly.

use super::{dcl_cb, pos_in, temps};
use vmmate_dxbc::ShaderKind::Pixel;
use vmmate_dxbc::asm::*;
use vmmate_dxbc::opcodes::reg;

pub struct Case {
    pub name: &'static str,
    pub shader: Vec<u8>,
    /// cb0[0..3] as raw words.
    pub cb: [[u32; 4]; 3],
    pub want: [u32; 2],
}

fn a(swz: &str) -> Opnd {
    cb(0, 0, swz)
}
fn b(swz: &str) -> Opnd {
    cb(0, 1, swz)
}
fn c(swz: &str) -> Opnd {
    cb(0, 2, swz)
}

pub fn ps(body: impl FnOnce(&mut Asm)) -> Vec<u8> {
    let mut p = Asm::new(Pixel, 5, 0);
    temps(&mut p, 4);
    dcl_cb(&mut p, 0, 3);
    p.ins("mov", &[r(0, "xyzw"), Opnd::imm([0; 4])]);
    body(&mut p);
    p.ins("and", &[r(3, "xz"), rs(0, "xxyy"), Opnd::imm([0xffff; 4])])
        .ins("ushr", &[r(3, "yw"), rs(0, "xxyy"), Opnd::imm([16; 4])])
        .ins("utof", &[o(0, "xyzw"), rs(3, "xyzw")])
        .ins("ret", &[]);
    shader(&[pos_in()], &[Sig::f("SV_Target", 0, 0, 0, 0xf)], &p)
}

fn unary(op: &'static str) -> Vec<u8> {
    ps(|p| {
        p.ins(op, &[r(0, "xy"), a("xyxx")]);
    })
}

const F: fn(f32) -> u32 = f32::to_bits;
const Z: [u32; 4] = [0; 4];

fn case(name: &'static str, shader: Vec<u8>, cb: [[u32; 4]; 3], want: [u32; 2]) -> Case {
    Case {
        name,
        shader,
        cb,
        want,
    }
}

pub fn cases() -> Vec<Case> {
    let m = u32::MAX;
    let ubfe = || {
        ps(|p| {
            p.ins("ubfe", &[r(0, "xy"), b("xyxx"), c("xyxx"), a("xyxx")]);
        })
    };
    let ibfe = || {
        ps(|p| {
            p.ins("ibfe", &[r(0, "xy"), b("xyxx"), c("xyxx"), a("xyxx")]);
        })
    };
    let bfi = || {
        ps(|p| {
            p.ins(
                "bfi",
                &[
                    r(0, "xy"),
                    a("xyxx"),
                    b("xyxx"),
                    c("xyxx"),
                    Opnd::imm([m; 4]),
                ],
            );
        })
    };
    let swapc = ps(|p| {
        p.ins("mov", &[r(1, "xyzw"), a("xyzw")])
            .ins("mov", &[r(2, "xyzw"), b("xyzw")])
            .ins(
                "swapc",
                &[
                    r(1, "xy"),
                    r(2, "xy"),
                    c("xyxx"),
                    rs(1, "xyxx"),
                    rs(2, "xyxx"),
                ],
            )
            .ins("mov", &[r(0, "x"), rs(1, "x")])
            .ins("mov", &[r(0, "y"), rs(2, "y")]);
    });
    let udiv = || {
        ps(|p| {
            p.ins("mov", &[r(1, "xyzw"), a("xyzw")])
                .ins("mov", &[r(2, "xyzw"), b("xyzw")])
                .ins("udiv", &[r(1, "x"), r(2, "x"), rs(1, "x"), rs(2, "x")])
                .ins("mov", &[r(0, "x"), rs(1, "x")])
                .ins("mov", &[r(0, "y"), rs(2, "x")]);
        })
    };
    let imul = ps(|p| {
        p.ins("imul", &[r(1, "x"), r(2, "x"), a("x"), b("x")])
            .ins("mov", &[r(0, "x"), rs(1, "x")])
            .ins("mov", &[r(0, "y"), rs(2, "x")]);
    });
    let switch = || {
        ps(|p| {
            let sel = Opnd::sel1(reg::CONSTANT_BUFFER, &[0, 0], "x");
            p.ins("switch", &[sel])
                .ins("case", &[Opnd::imm1(1)])
                .ins("mov", &[r(0, "x"), Opnd::imm1(10)])
                .ins("break", &[])
                .ins("case", &[Opnd::imm1(2)])
                .ins("case", &[Opnd::imm1(3)])
                .ins("mov", &[r(0, "x"), Opnd::imm1(20)])
                .ins("break", &[])
                .ins("default", &[])
                .ins("mov", &[r(0, "x"), Opnd::imm1(99)])
                .ins("break", &[])
                .ins("endswitch", &[]);
        })
    };
    let icb = ps(|p| {
        p.icb(&[1, 2, 3, 4, 5, 6, 7, 8]).ins(
            "mov",
            &[
                r(0, "xy"),
                Opnd::new(
                    reg::IMMEDIATE_CONSTANT_BUFFER,
                    4,
                    (1, 0b1110_1110), // .zwzw
                    &[Idx::Rel(0, Opnd::sel1(reg::CONSTANT_BUFFER, &[0, 0], "x"))],
                ),
            ],
        );
    });
    vec![
        case(
            "countbits",
            unary("countbits"),
            [[0xf0f0_0001, 0, 0, 0], Z, Z],
            [9, 0],
        ),
        case(
            "firstbit_hi",
            unary("firstbit_hi"),
            [[0x0001_0000, 0, 0, 0], Z, Z],
            [15, m],
        ),
        case(
            "firstbit_lo",
            unary("firstbit_lo"),
            [[0x0001_0000, 0, 0, 0], Z, Z],
            [16, m],
        ),
        case(
            "firstbit_shi neg/pos",
            unary("firstbit_shi"),
            [[0xffff_0000, 5, 0, 0], Z, Z],
            [16, 29],
        ),
        case(
            "firstbit_shi -1/0",
            unary("firstbit_shi"),
            [[m, 0, 0, 0], Z, Z],
            [m, m],
        ),
        case(
            "ubfe field / wide",
            ubfe(),
            [
                [0x1234_5678, 0x1234_5678, 0, 0],
                [8, 20, 0, 0],
                [4, 20, 0, 0],
            ],
            [0x67, 0x123],
        ),
        case(
            "ubfe width 0 / width 32",
            ubfe(),
            [
                [0x1234_5678, 0x1234_5678, 0, 0],
                [0, 32, 0, 0],
                [4, 4, 0, 0],
            ],
            [0, 0],
        ),
        case(
            "ibfe sign extends",
            ibfe(),
            [
                [0x1234_5f78, 0x8000_0000, 0, 0],
                [8, 20, 0, 0],
                [4, 20, 0, 0],
            ],
            [0xffff_fff7, 0xffff_f800],
        ),
        case(
            "bfi",
            bfi(),
            [[8, 0, 0, 0], [4, 4, 0, 0], [0xab, 0xab, 0, 0]],
            [0xffff_fabf, m],
        ),
        case(
            "bfrev",
            unary("bfrev"),
            [[1, 0x8000_0000, 0, 0], Z, Z],
            [0x8000_0000, 1],
        ),
        case(
            "f32tof16",
            unary("f32tof16"),
            [[F(1.0), F(-2.5), 0, 0], Z, Z],
            [0x3c00, 0xc100],
        ),
        case(
            "f16tof32",
            unary("f16tof32"),
            [[0x3c00, 0xffff_c100, 0, 0], Z, Z],
            [F(1.0), F(-2.5)],
        ),
        case(
            "swapc with aliased destinations",
            swapc,
            [[1, 2, 0, 0], [3, 4, 0, 0], [m, 0, 0, 0]],
            [3, 4],
        ),
        case(
            "udiv with aliased destinations",
            udiv(),
            [[17, 0, 0, 0], [5, 0, 0, 0], Z],
            [3, 2],
        ),
        case("udiv by zero", udiv(), [[17, 0, 0, 0], Z, Z], [m, m]),
        case(
            "imul 64-bit product",
            imul,
            [[(-3i32) as u32, 0, 0, 0], [0x4000_0000, 0, 0, 0], Z],
            [m, 0x4000_0000],
        ),
        case(
            "ftoi saturates",
            unary("ftoi"),
            [[F(3e9), F(-3e9), 0, 0], Z, Z],
            [0x7fff_ffff, 0x8000_0000],
        ),
        case(
            "ftoi nan / trunc",
            unary("ftoi"),
            [[F(f32::NAN), F(-7.9), 0, 0], Z, Z],
            [0, (-7i32) as u32],
        ),
        case(
            "ftou saturates",
            unary("ftou"),
            [[F(-1.0), F(5e9), 0, 0], Z, Z],
            [0, m],
        ),
        case(
            "ftou nan / trunc",
            unary("ftou"),
            [[F(f32::NAN), F(7.9), 0, 0], Z, Z],
            [0, 7],
        ),
        case("switch case 1", switch(), [[1, 0, 0, 0], Z, Z], [10, 0]),
        case(
            "switch empty case falls through",
            switch(),
            [[2, 0, 0, 0], Z, Z],
            [20, 0],
        ),
        case("switch case 3", switch(), [[3, 0, 0, 0], Z, Z], [20, 0]),
        case("switch default", switch(), [[7, 0, 0, 0], Z, Z], [99, 0]),
        case(
            "immediate constant buffer, relative index",
            icb,
            [[1, 0, 0, 0], Z, Z],
            [7, 8],
        ),
    ]
}
