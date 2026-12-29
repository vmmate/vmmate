//! Shaders of the fixed-frame D3D11 guest test (tests/d3d11/fixedframes): hand-assembled SM5
//! programs, embedded by fixedframes.c through the generated tests/d3d11/fixedframes/shaders.h.
//! This test checks that the committed header matches the programs below and that each one translates (the
//! append/consume ones only with Options::append_consume, as VMMATE_DXBC_NEXT=1 enables it; without it they are
//! refused, as on main). FIXEDFRAMES_WRITE=1 cargo test -p vmmate-dxbc --test fixedframes rewrites the header.
//!
//! Layout (fixedframes.c draws a 256x256 R8G8B8A8_UNORM target; cb0[0].x = frame f):
//! - cs_spawn [64,1,1]: thread i < 16 + (5f & 31) appends i to u0 (structured, stride 4, append counter).
//! - cs_args [1,1,1]: n = t0 (raw: the count CopyStructureCount wrote); u0 (raw, indirect args) = dispatch {n, 1, 1}
//!   at byte 0, DrawInstanced {6, n, StartVertex 8, StartInstance 5} at 16, DrawIndexedInstanced {6, 1 + (3f & 15),
//!   StartIndex 3, BaseVertex 4, StartInstance 5} at 32.
//! - cs_consume [1,1,1] (DispatchIndirect, n groups, no guard): each group consumes one id from u0 and appends it to u1,
//!   so too few groups leave u1's count below n and too many above it (and u0's counter not at 0).
//! - The vertex shaders read CORNER (v2, uint, per vertex, slot 0) and INST (v3, uint, per instance, slot 1) through the
//!   input assembler, which is where D3D applies StartVertex, BaseVertex and StartInstance: SV_VertexID includes none of
//!   them and SV_InstanceID excludes StartInstance (Windows-verified, Wine's test_vertex_id). Slot 0 holds corners
//!   0 1 2 3 at elements 4-7 (the grid, BaseVertex 4) and 0 1 2 2 1 3 at 8-13 (the particles, StartVertex 8); slot 1 holds
//!   k at element 5 + k. Every other element is 77, so a backend that drops or misapplies a start/base field draws a
//!   different image, and one whose SV_InstanceID differs from INST shifts a colour channel by the difference.
//! - vs_particle + ps_color (DrawInstancedIndirect): instance INST = k draws id = t0[k] (structured) as a 24x12 square
//!   at (32 (id & 7) + 4, 16 (id >> 3) + 2), colour ((37 id + 11 f) & 255, 91 id & 255, (29 f + 64) & 255).
//! - vs_grid + ps_color (DrawIndexedInstancedIndirect, index buffer 9 9 9 0 1 2 2 1 3 from StartIndex 3): instance
//!   INST = j draws a 20x20 square at (32 (j & 7) + 6, 128 + 32 (j >> 3) + 6 + 2 (f & 3)), colour ((53 j + 7 f) & 255,
//!   200, 17 j & 255).
//!
//! Every corner is on a pixel edge and every colour is k / 255, so the expected image is exact.
//!
//! The DXBC is hand-assembled, not fxc-shaped: no RDEF or STAT chunk, no dcl_globalFlags, no _indexable tokens. It
//! proves the translator and executor paths, not the decoding of what fxc emits around them.

mod shaders;

use shaders::probe::{dcl_raw, dcl_structured, dcl_thread_group, dcl_uav_raw, dcl_uav_structured};
use shaders::{dcl_cb, dcl_input_ps, temps};
use vmmate_dxbc::ShaderKind::{Compute, Pixel, Vertex};
use vmmate_dxbc::asm::*;
use vmmate_dxbc::msl::{Options, TranslateError, translate, translate_with};
use vmmate_dxbc::opcodes::reg;

const HEADER: &str = "../../tests/d3d11/fixedframes/shaders.h";

fn l(v: u32) -> Opnd {
    Opnd::imm1(v)
}

fn x(i: u32, lane: &str) -> Opnd {
    Opnd::sel1(reg::TEMP, &[i], lane)
}

fn tid() -> Opnd {
    Opnd::sel1(reg::INPUT_THREAD_ID, &[], "x")
}

fn frame() -> Opnd {
    Opnd::sel1(reg::CONSTANT_BUFFER, &[0, 0], "x")
}

fn uav_src(n: u32) -> Opnd {
    Opnd::src(reg::UNORDERED_ACCESS_VIEW, &[n], "xxxx")
}

fn cs(group: [u32; 3], decls: impl FnOnce(&mut Asm), body: impl FnOnce(&mut Asm)) -> Vec<u8> {
    let mut a = Asm::new(Compute, 5, 0);
    decls(&mut a);
    a.ins("dcl_input", &[Opnd::dst(reg::INPUT_THREAD_ID, &[], "x")]);
    temps(&mut a, 3);
    dcl_thread_group(&mut a, group[0], group[1], group[2]);
    body(&mut a);
    a.ins("ret", &[]);
    shader(&[], &[], &a)
}

pub fn cs_spawn() -> Vec<u8> {
    cs(
        [64, 1, 1],
        |a| {
            dcl_cb(a, 0, 1);
            dcl_uav_structured(a, 0, 4);
        },
        |a| {
            a.ins("imad", &[r(0, "x"), frame(), l(5), l(0)])
                .ins("and", &[r(0, "x"), x(0, "x"), l(31)])
                .ins("iadd", &[r(0, "x"), x(0, "x"), l(16)])
                .ins("ult", &[r(0, "y"), tid(), x(0, "x")])
                .insc("if", 0x80, &[x(0, "y")])
                .ins("imm_atomic_alloc", &[r(1, "x"), u(0, "x")])
                .ins("store_structured", &[u(0, "x"), x(1, "x"), l(0), tid()])
                .ins("endif", &[]);
        },
    )
}

pub fn cs_args() -> Vec<u8> {
    cs(
        [1, 1, 1],
        |a| {
            dcl_cb(a, 0, 1);
            dcl_raw(a, 0);
            dcl_uav_raw(a, 0);
        },
        |a| {
            a.ins("ld_raw", &[r(0, "x"), l(0), t(0, "xxxx")])
                .ins("mov", &[r(1, "x"), x(0, "x")])
                .ins("mov", &[r(1, "yz"), Opnd::imm([1, 1, 1, 1])])
                .ins("store_raw", &[u(0, "xyz"), l(0), rs(1, "xyzx")])
                .ins("mov", &[r(2, "x"), l(6)])
                .ins("mov", &[r(2, "y"), x(0, "x")])
                .ins("mov", &[r(2, "zw"), Opnd::imm([0, 0, 8, 5])])
                .ins("store_raw", &[u(0, "xyzw"), l(16), rs(2, "xyzw")])
                .ins("imad", &[r(0, "y"), frame(), l(3), l(0)])
                .ins("and", &[r(0, "y"), x(0, "y"), l(15)])
                .ins("iadd", &[r(2, "y"), x(0, "y"), l(1)])
                .ins("mov", &[r(2, "zw"), Opnd::imm([0, 0, 3, 4])])
                .ins("store_raw", &[u(0, "xyzw"), l(32), rs(2, "xyzw")])
                .ins("store_raw", &[u(0, "x"), l(48), l(5)]);
        },
    )
}

pub fn cs_consume() -> Vec<u8> {
    cs(
        [1, 1, 1],
        |a| {
            dcl_uav_structured(a, 0, 4);
            dcl_uav_structured(a, 1, 4);
        },
        |a| {
            a.ins("imm_atomic_consume", &[r(0, "z"), u(0, "x")])
                .ins("ld_structured", &[r(1, "x"), x(0, "z"), l(0), uav_src(0)])
                .ins("imm_atomic_alloc", &[r(0, "w"), u(1, "x")])
                .ins("store_structured", &[u(1, "x"), x(0, "w"), l(0), x(1, "x")]);
        },
    )
}

fn vs(decls: impl FnOnce(&mut Asm), body: impl FnOnce(&mut Asm)) -> Vec<u8> {
    let mut a = Asm::new(Vertex, 5, 0);
    decls(&mut a);
    dcl_cb(&mut a, 0, 1);
    a.full(
        "dcl_input_sgv",
        0,
        &[],
        &[Opnd::dst(reg::INPUT, &[0], "x")],
        &[sv::VERTEX_ID],
    )
    .full(
        "dcl_input_sgv",
        0,
        &[],
        &[Opnd::dst(reg::INPUT, &[1], "x")],
        &[sv::INSTANCE_ID],
    )
    .ins("dcl_input", &[Opnd::dst(reg::INPUT, &[2], "x")])
    .ins("dcl_input", &[Opnd::dst(reg::INPUT, &[3], "x")])
    .full(
        "dcl_output_siv",
        0,
        &[],
        &[Opnd::dst(reg::OUTPUT, &[0], "xyzw")],
        &[sv::POSITION],
    )
    .ins("dcl_output", &[Opnd::dst(reg::OUTPUT, &[1], "xyzw")]);
    temps(&mut a, 4);
    // r3.x = SV_InstanceID - INST: 0 when the instance id leaves StartInstance out, as on D3D
    a.ins("ineg", &[r(3, "x"), v(3, "x")])
        .ins("iadd", &[r(3, "x"), x(3, "x"), v(1, "x")]);
    body(&mut a);
    // r2.xy = pixel corner -> clip space (exact: /128 is a power of two); r1.xyz = colour bytes -> k / 255
    a.ins("utof", &[r(2, "xy"), rs(2, "xyxx")])
        .ins(
            "mad",
            &[
                o(0, "xy"),
                rs(2, "xyxx"),
                Opnd::immf([1.0 / 128.0, -1.0 / 128.0, 0.0, 0.0]),
                Opnd::immf([-1.0, 1.0, 0.0, 0.0]),
            ],
        )
        .ins("mov", &[o(0, "zw"), Opnd::immf([0.0, 0.0, 0.5, 1.0])])
        .ins("utof", &[r(1, "xyz"), rs(1, "xyzx")])
        .ins(
            "mul",
            &[o(1, "xyz"), rs(1, "xyzx"), Opnd::immf([1.0 / 255.0; 4])],
        )
        .ins("mov", &[o(1, "w"), Opnd::immf([1.0; 4])])
        .ins("ret", &[]);
    shader(
        &[
            Sig("SV_VertexID", 0, sv::VERTEX_ID, 1, 0, 0x1),
            Sig("SV_InstanceID", 0, sv::INSTANCE_ID, 1, 1, 0x1),
            Sig("CORNER", 0, 0, 1, 2, 0x1),
            Sig("INST", 0, 0, 1, 3, 0x1),
        ],
        &[
            Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
            Sig::f("COLOR", 0, 0, 1, 0xf),
        ],
        &a,
    )
}

pub fn vs_particle() -> Vec<u8> {
    vs(
        |a| dcl_structured(a, 0, 4),
        |a| {
            a.ins("ld_structured", &[r(0, "x"), v(3, "x"), l(0), t(0, "xxxx")])
                .ins("and", &[r(1, "x"), v(2, "x"), l(1)])
                .ins("ushr", &[r(1, "y"), v(2, "x"), l(1)])
                .ins("and", &[r(2, "x"), x(0, "x"), l(7)])
                .ins("ushr", &[r(2, "y"), x(0, "x"), l(3)])
                .ins("imad", &[r(2, "x"), x(2, "x"), l(32), l(4)])
                .ins("imad", &[r(2, "y"), x(2, "y"), l(16), l(2)])
                .ins("imad", &[r(2, "x"), x(1, "x"), l(24), x(2, "x")])
                .ins("imad", &[r(2, "y"), x(1, "y"), l(12), x(2, "y")])
                .ins("imad", &[r(1, "x"), x(0, "x"), l(37), l(0)])
                .ins("imad", &[r(1, "x"), frame(), l(11), x(1, "x")])
                .ins("and", &[r(1, "x"), x(1, "x"), l(255)])
                .ins("imad", &[r(1, "y"), x(0, "x"), l(91), l(0)])
                .ins("and", &[r(1, "y"), x(1, "y"), l(255)])
                .ins("imad", &[r(1, "z"), frame(), l(29), l(64)])
                .ins("iadd", &[r(1, "z"), x(1, "z"), x(3, "x")])
                .ins("and", &[r(1, "z"), x(1, "z"), l(255)]);
        },
    )
}

pub fn vs_grid() -> Vec<u8> {
    vs(
        |_| {},
        |a| {
            a.ins("and", &[r(1, "x"), v(2, "x"), l(1)])
                .ins("ushr", &[r(1, "y"), v(2, "x"), l(1)])
                .ins("and", &[r(2, "x"), v(3, "x"), l(7)])
                .ins("ushr", &[r(2, "y"), v(3, "x"), l(3)])
                .ins("imad", &[r(2, "x"), x(2, "x"), l(32), l(6)])
                .ins("and", &[r(0, "x"), frame(), l(3)])
                .ins("imad", &[r(0, "x"), x(0, "x"), l(2), l(134)])
                .ins("imad", &[r(2, "y"), x(2, "y"), l(32), x(0, "x")])
                .ins("imad", &[r(2, "x"), x(1, "x"), l(20), x(2, "x")])
                .ins("imad", &[r(2, "y"), x(1, "y"), l(20), x(2, "y")])
                .ins("imad", &[r(1, "x"), v(3, "x"), l(53), l(0)])
                .ins("imad", &[r(1, "x"), frame(), l(7), x(1, "x")])
                .ins("and", &[r(1, "x"), x(1, "x"), l(255)])
                .ins("iadd", &[r(1, "y"), x(3, "x"), l(200)])
                .ins("imad", &[r(1, "z"), v(3, "x"), l(17), l(0)])
                .ins("and", &[r(1, "z"), x(1, "z"), l(255)]);
        },
    )
}

pub fn ps_color() -> Vec<u8> {
    let mut a = Asm::new(Pixel, 5, 0);
    dcl_input_ps(&mut a, 1, 1, "xyzw");
    a.ins("dcl_output", &[Opnd::dst(reg::OUTPUT, &[0], "xyzw")])
        .ins("mov", &[o(0, "xyzw"), v(1, "xyzw")])
        .ins("ret", &[]);
    shader(
        &[
            Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
            Sig::f("COLOR", 0, 0, 1, 0xf),
        ],
        &[Sig::f("SV_Target", 0, sv::TARGET, 0, 0xf)],
        &a,
    )
}

fn all() -> Vec<(&'static str, Vec<u8>, bool)> {
    vec![
        ("ff_cs_spawn", cs_spawn(), true),
        ("ff_cs_args", cs_args(), false),
        ("ff_cs_consume", cs_consume(), true),
        ("ff_vs_particle", vs_particle(), false),
        ("ff_vs_grid", vs_grid(), false),
        ("ff_ps_color", ps_color(), false),
    ]
}

fn header() -> String {
    let mut s = String::from(
        "/* Generated by crates/vmmate-dxbc/tests/fixedframes.rs (FIXEDFRAMES_WRITE=1 cargo test -p vmmate-dxbc\n * --test fixedframes); do not edit. Hand-assembled SM5 DXBC with valid checksums. */\n",
    );
    for (name, bytes, _) in all() {
        s.push_str(&format!(
            "static const unsigned char {name}[{}] = {{",
            bytes.len()
        ));
        for (i, b) in bytes.iter().enumerate() {
            s.push_str(if i % 16 == 0 { "\n    " } else { " " });
            s.push_str(&format!("0x{b:02x},"));
        }
        s.push_str("\n};\n");
    }
    s
}

#[test]
fn shaders_translate_and_append_consume_needs_next() {
    let next = Options {
        append_consume: true,
        ..Default::default()
    };
    for (name, bytes, appcons) in all() {
        if appcons {
            match translate(&bytes) {
                Err(TranslateError::Unsupported(m)) => {
                    assert!(m.contains("append/consume"), "{name}: {m}")
                }
                other => panic!("{name}: {other:?}"),
            }
        } else {
            translate(&bytes).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        }
        translate_with(&bytes, next).unwrap_or_else(|e| panic!("{name} (append_consume): {e:?}"));
    }
}

#[test]
fn committed_header_matches() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(HEADER);
    let want = header();
    if std::env::var("FIXEDFRAMES_WRITE").as_deref() == Ok("1") {
        std::fs::write(&path, &want).unwrap();
    }
    let got = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        got == want,
        "{} is stale: rerun with FIXEDFRAMES_WRITE=1",
        path.display()
    );
}
