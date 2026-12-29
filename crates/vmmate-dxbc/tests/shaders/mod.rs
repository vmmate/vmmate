//! Catalog of hand-assembled shaders exercising translator features. Shared by the
//! translator's MSL tests (crates/vmmate-dxbc/tests) and the Metal compile / draw tests
//! (crates/vmmate-metal/tests, included via #[path]), so every feature is checked both
//! as text and against Apple's compiler.
#![allow(
    dead_code,
    reason = "shared by several test binaries (or included by #[path]); each uses only part of it"
)]

pub mod alu;
pub mod cs;
pub mod iso;
pub mod probe;
pub mod tex;

use vmmate_dxbc::ShaderKind::{self, Pixel, Vertex};
use vmmate_dxbc::asm::*;
use vmmate_dxbc::opcodes::reg;

/// A pixel shader writing SV_Target0 (float4) from its body; `ins` is the input
/// signature (position at v0 by convention).
pub fn ps(ins: &[Sig<'_>], body: impl FnOnce(&mut Asm)) -> Vec<u8> {
    let mut a = Asm::new(Pixel, 5, 0);
    body(&mut a);
    a.ins("ret", &[]);
    shader(ins, &[Sig::f("SV_Target", 0, 0, 0, 0xf)], &a)
}

pub fn pos_in() -> Sig<'static> {
    Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)
}

pub fn uv_in() -> Sig<'static> {
    Sig::f("TEXCOORD", 0, 0, 1, 0x3)
}

/// Full-screen triangle from SV_VertexID (no vertex buffers): o0 = position (z/w = 0.25),
/// o1.xy = uv in [0, 2] (D3D convention: uv (0,0) at the top left).
pub fn fullscreen_vs() -> Vec<u8> {
    fullscreen_vs_w(1.0)
}

/// As `fullscreen_vs`, with clip-space w = `w` (same pixels, different 1/w).
pub fn fullscreen_vs_w(w: f32) -> Vec<u8> {
    let mut a = Asm::new(Vertex, 4, 0);
    temps(&mut a, 1);
    a.ins("ishl", &[r(0, "x"), v(0, "x"), Opnd::imm1(1)])
        .ins("and", &[r(0, "x"), rs(0, "x"), Opnd::imm1(2)])
        .ins("and", &[r(0, "y"), v(0, "x"), Opnd::imm1(2)])
        .ins("utof", &[r(0, "xy"), rs(0, "xyxx")])
        .ins(
            "mad",
            &[
                o(0, "xy"),
                rs(0, "xyxx"),
                Opnd::immf([2.0 * w, -2.0 * w, 0.0, 0.0]),
                Opnd::immf([-w, w, 0.0, 0.0]),
            ],
        )
        .ins("mov", &[o(0, "zw"), Opnd::immf([0.0, 0.0, 0.25 * w, w])])
        .ins("mov", &[o(1, "xy"), rs(0, "xyxx")])
        .ins("ret", &[]);
    shader(
        &[Sig("SV_VertexID", 0, sv::VERTEX_ID, 1, 0, 0x1)],
        &[
            Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
            Sig::f("TEXCOORD", 0, 0, 1, 0x3),
        ],
        &a,
    )
}

/// dcl_temps n.
pub fn temps(a: &mut Asm, n: u32) {
    a.full("dcl_temps", 0, &[], &[], &[n]);
}

/// dcl_constant_buffer cb{n}[size] (immediate indexed).
pub fn dcl_cb(a: &mut Asm, n: u32, size: u32) {
    a.ins(
        "dcl_constant_buffer",
        &[Opnd::src(reg::CONSTANT_BUFFER, &[n, size], "xyzw")],
    );
}

/// dcl_input_ps with interpolation `mode` for v{reg}.mask.
pub fn dcl_input_ps(a: &mut Asm, mode: u32, r: u32, mask: &str) {
    a.insc("dcl_input_ps", mode, &[Opnd::dst(reg::INPUT, &[r], mask)]);
}

/// The vertex shader catalog shader `name`'s kind, for reporting.
pub fn kind_of(bytes: &[u8]) -> ShaderKind {
    let c = vmmate_dxbc::Container::parse(bytes).unwrap();
    vmmate_dxbc::program_header(c.program().unwrap())
        .unwrap()
        .kind
}

/// Every catalog shader that must translate, by name.
pub fn all() -> Vec<(String, Vec<u8>)> {
    let named = vec![
        ("fullscreen_vs", fullscreen_vs()),
        ("ps_position", ps_position()),
        ("ps_system_values", ps_system_values()),
        ("ps_interpolation_modes", ps_interpolation_modes()),
        ("ps_depth_coverage_stencil", ps_depth_coverage_stencil()),
        ("ps_no_outputs", ps_no_outputs()),
        ("vs_clip_distance_layer", vs_clip_distance_layer()),
        ("vs_sparse_inputs", vs_sparse_inputs()),
        ("ps_color", ps_color()),
        ("vs_vertex_id_points", vs_vertex_id_points()),
    ];
    named
        .into_iter()
        .chain(tex::all())
        .chain(cs::all())
        .map(|(n, b)| (n.to_string(), b))
        .chain(tex::matrix())
        .chain(
            alu::cases()
                .into_iter()
                .map(|c| (format!("alu {}", c.name), c.shader)),
        )
        .collect()
}

/// Inputs at sparse registers: POSITION v3.xy (float), COLOR v17 (float),
/// TEXCOORD5 v29.x (uint). o0 = (v3.xy, 0, 1), o1 (COLOR0) = v17 + 0.25 * float(v29.x).
pub fn vs_sparse_inputs() -> Vec<u8> {
    let mut a = Asm::new(Vertex, 4, 0);
    temps(&mut a, 1);
    a.ins("mov", &[o(0, "xy"), v(3, "xyxx")])
        .ins("mov", &[o(0, "zw"), Opnd::immf([0.0, 0.0, 0.0, 1.0])])
        .ins("utof", &[r(0, "x"), v(29, "x")])
        .ins(
            "mul",
            &[r(0, "x"), rs(0, "x"), Opnd::imm1(0.25f32.to_bits())],
        )
        .ins("add", &[o(1, "xyzw"), v(17, "xyzw"), rs(0, "x")])
        .ins("ret", &[]);
    shader(
        &[
            Sig::f("POSITION", 0, 0, 3, 0x3),
            Sig::f("COLOR", 0, 0, 17, 0xf),
            Sig("TEXCOORD", 5, 0, 1, 29, 0x1),
        ],
        &[
            Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
            Sig::f("COLOR", 0, 0, 1, 0xf),
        ],
        &a,
    )
}

/// Wine's d3d11 test_vertex_id shader (verified on Windows) as a point renderer:
/// inputs ID (uint, v0, from the vertex buffer), SV_InstanceID (v1), SV_VertexID (v2).
/// Each vertex becomes a point at pixel (ID, SV_InstanceID) of a 16x2 target with
/// COLOR0 = (ID, SV_InstanceID, SV_VertexID, 0).
pub fn vs_vertex_id_points() -> Vec<u8> {
    let mut a = Asm::new(Vertex, 4, 0);
    temps(&mut a, 1);
    a.ins("utof", &[r(0, "x"), v(0, "x")])
        .ins("utof", &[r(0, "y"), v(1, "x")])
        .ins("utof", &[r(0, "z"), v(2, "x")])
        .ins(
            "mad",
            &[
                o(0, "xy"),
                rs(0, "xyxx"),
                Opnd::immf([0.125, -1.0, 0.0, 0.0]),
                Opnd::immf([-0.9375, 0.5, 0.0, 0.0]),
            ],
        )
        .ins("mov", &[o(0, "zw"), Opnd::immf([0.0, 0.0, 0.0, 1.0])])
        .ins("mov", &[o(1, "xyz"), rs(0, "xyzx")])
        .ins("mov", &[o(1, "w"), Opnd::imm1(0)])
        .ins("ret", &[]);
    shader(
        &[
            Sig("ID", 0, 0, 1, 0, 0x1),
            Sig("SV_InstanceID", 0, sv::INSTANCE_ID, 1, 1, 0x1),
            Sig("SV_VertexID", 0, sv::VERTEX_ID, 1, 2, 0x1),
        ],
        &[
            Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
            Sig::f("COLOR", 0, 0, 1, 0xf),
        ],
        &a,
    )
}

/// o0 = COLOR0 (v1).
pub fn ps_color() -> Vec<u8> {
    ps(&[pos_in(), Sig::f("COLOR", 0, 0, 1, 0xf)], |a| {
        a.ins("mov", &[o(0, "xyzw"), v(1, "xyzw")]);
    })
}

/// o0 = SV_Position (as D3D sees it: pixel center xy, z, w).
pub fn ps_position() -> Vec<u8> {
    ps(&[pos_in()], |a| {
        a.insc(
            "dcl_input_ps_siv",
            4,
            &[Opnd::dst(reg::INPUT, &[0], "xyzw")],
        );
        a.ins("mov", &[o(0, "xyzw"), v(0, "xyzw")]);
    })
}

/// o0 = (front face ? 1 : 0, sample index, primitive id, 0).
pub fn ps_system_values() -> Vec<u8> {
    ps(
        &[
            pos_in(),
            Sig("SV_IsFrontFace", 0, sv::IS_FRONT_FACE, 1, 1, 0x1),
            Sig("SV_SampleIndex", 0, sv::SAMPLE_INDEX, 1, 1, 0x2),
            Sig("SV_PrimitiveID", 0, sv::PRIMITIVE_ID, 1, 1, 0x4),
        ],
        |a| {
            temps(a, 1);
            a.ins("and", &[r(0, "x"), v(1, "x"), Opnd::imm1(0x3f80_0000)])
                .ins("utof", &[r(0, "yz"), v(1, "xyzx")])
                .ins("mov", &[r(0, "w"), Opnd::imm1(0)])
                .ins("mov", &[o(0, "xyzw"), rs(0, "xyzw")]);
        },
    )
}

/// TEXCOORD0..6 with interpolation modes 1..7 summed into o0.
pub fn ps_interpolation_modes() -> Vec<u8> {
    let ins: Vec<Sig<'_>> = [pos_in()]
        .into_iter()
        .chain((0..7).map(|i| Sig::f("TEXCOORD", i, 0, i + 1, 0xf)))
        .collect();
    ps(&ins, |a| {
        temps(a, 1);
        for m in 1..=7 {
            dcl_input_ps(a, m, m, "xyzw");
        }
        a.ins("mov", &[r(0, "xyzw"), v(1, "xyzw")]);
        for m in 2..=7 {
            a.ins("add", &[r(0, "xyzw"), rs(0, "xyzw"), v(m, "xyzw")]);
        }
        a.ins("mov", &[o(0, "xyzw"), rs(0, "xyzw")]);
    })
}

/// SV_Target0 + SV_Depth + SV_Coverage + SV_StencilRef.
pub fn ps_depth_coverage_stencil() -> Vec<u8> {
    let mut a = Asm::new(Pixel, 5, 0);
    a.ins("mov", &[o(0, "xyzw"), Opnd::immf([0.25, 0.5, 0.75, 1.0])])
        .ins(
            "mov",
            &[
                Opnd::scalar(reg::OUTPUT_DEPTH, &[]),
                Opnd::imm1(0.5f32.to_bits()),
            ],
        )
        .ins(
            "mov",
            &[Opnd::scalar(reg::OUTPUT_COVERAGE_MASK, &[]), Opnd::imm1(1)],
        )
        .ins(
            "mov",
            &[Opnd::scalar(reg::OUTPUT_STENCIL_REF, &[]), Opnd::imm1(7)],
        )
        .ins("ret", &[]);
    shader(
        &[pos_in()],
        &[
            Sig::f("SV_Target", 0, 0, 0, 0xf),
            Sig::f("SV_Depth", 0, 0, 0xffff_ffff, 0x1),
            Sig("SV_Coverage", 0, 0, 1, 0xffff_ffff, 0x1),
            Sig("SV_StencilRef", 0, 0, 1, 0xffff_ffff, 0x1),
        ],
        &a,
    )
}

/// SV_Target0 = (0.25, 0.5, 0.75, 0.4) and SV_Target1 = (0.1, 0.2, 0.3, 0.6): distinct
/// alphas, for the A8-as-R8 alpha-to-red variant.
pub fn ps_two_targets() -> Vec<u8> {
    let mut a = Asm::new(Pixel, 5, 0);
    a.ins("mov", &[o(0, "xyzw"), Opnd::immf([0.25, 0.5, 0.75, 0.4])])
        .ins("mov", &[o(1, "xyzw"), Opnd::immf([0.1, 0.2, 0.3, 0.6])])
        .ins("ret", &[]);
    shader(
        &[pos_in()],
        &[
            Sig::f("SV_Target", 0, 0, 0, 0xf),
            Sig::f("SV_Target", 1, 0, 1, 0xf),
        ],
        &a,
    )
}

/// A pixel shader with no outputs (discard only): the entry returns void.
pub fn ps_no_outputs() -> Vec<u8> {
    let mut a = Asm::new(Pixel, 4, 0);
    a.insc("discard", 0x80, &[Opnd::sel1(reg::INPUT, &[1], "x")])
        .ins("ret", &[]);
    shader(&[pos_in(), uv_in()], &[], &a)
}

/// VS writing SV_ClipDistance0.xy, SV_ClipDistance1.x and SV_RenderTargetArrayIndex.
pub fn vs_clip_distance_layer() -> Vec<u8> {
    let mut a = Asm::new(Vertex, 4, 0);
    a.ins("mov", &[o(0, "xyzw"), v(0, "xyzw")])
        .ins("mov", &[o(1, "xy"), Opnd::immf([1.0, -1.0, 0.0, 0.0])])
        .ins("mov", &[o(1, "z"), Opnd::imm1(1)])
        .ins("mov", &[o(2, "x"), Opnd::immf([0.5, 0.0, 0.0, 0.0])])
        .ins("ret", &[]);
    shader(
        &[Sig::f("POSITION", 0, 0, 0, 0xf)],
        &[
            Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
            Sig::f("SV_ClipDistance", 0, sv::CLIP_DISTANCE, 1, 0x3),
            Sig(
                "SV_RenderTargetArrayIndex",
                0,
                sv::RENDER_TARGET_ARRAY_INDEX,
                1,
                1,
                0x4,
            ),
            Sig::f("SV_ClipDistance", 1, sv::CLIP_DISTANCE, 2, 0x1),
        ],
        &a,
    )
}

/// Shaders the translator must reject, with a fragment of the expected error.
pub fn rejected() -> Vec<(&'static str, Vec<u8>, &'static str)> {
    let mut gs = Asm::new(ShaderKind::Geometry, 4, 0);
    gs.ins("ret", &[]);
    let mut vs_cull = Asm::new(Vertex, 4, 0);
    vs_cull.ins("ret", &[]);
    let mut ps_clip = Asm::new(Pixel, 4, 0);
    ps_clip.ins("ret", &[]);
    let mut vs_32 = Asm::new(Vertex, 4, 0);
    vs_32.ins("ret", &[]);
    let names: Vec<String> = (0..32).map(|i| format!("ATTR{i}")).collect();
    let ins32: Vec<Sig<'_>> = names
        .iter()
        .enumerate()
        .map(|(i, n)| Sig::f(n, 0, 0, i as u32, 0xf))
        .collect();
    vec![
        (
            "vs with 32 inputs",
            shader(
                &ins32,
                &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
                &vs_32,
            ),
            "more than 31 vertex inputs",
        ),
        (
            "geometry shader",
            shader(&[], &[], &gs),
            "run as Metal mesh functions",
        ),
        (
            "vs SV_CullDistance output",
            shader(
                &[],
                &[
                    Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
                    Sig::f("SV_CullDistance", 0, sv::CULL_DISTANCE, 1, 0x1),
                ],
                &vs_cull,
            ),
            "output system value 3",
        ),
        (
            "ps SV_ClipDistance input",
            shader(
                &[
                    pos_in(),
                    Sig::f("SV_ClipDistance", 0, sv::CLIP_DISTANCE, 1, 0x1),
                ],
                &[Sig::f("SV_Target", 0, 0, 0, 0xf)],
                &ps_clip,
            ),
            "input system value 2",
        ),
        (
            "UAV in a vertex shader",
            {
                let mut a = Asm::new(Vertex, 5, 0);
                probe::dcl_uav_raw(&mut a, 0);
                a.ins("ret", &[]);
                shader(&[], &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)], &a)
            },
            "UAVs in vertex shaders",
        ),
        (
            "compute shader without dcl_thread_group",
            {
                let mut a = Asm::new(ShaderKind::Compute, 5, 0);
                a.ins("ret", &[]);
                shader(&[], &[], &a)
            },
            "without dcl_thread_group",
        ),
        (
            "sample_c on a 3D texture",
            tex_case(probe::dim::TEX3D, true, "sample_c"),
            "comparison sampling of t0",
        ),
        (
            "ld on a cube texture",
            tex_case(probe::dim::CUBE, false, "ld"),
            "ld on resource dimension 6",
        ),
        (
            "gather4 on a 3D texture",
            tex_case(probe::dim::TEX3D, false, "gather4"),
            "gather4 on resource dimension 5",
        ),
    ]
}

/// A pixel shader running texture instruction `op` on t0 of dimension `d`.
fn tex_case(d: u32, cmp: bool, op: &str) -> Vec<u8> {
    ps(&[pos_in()], |a| {
        temps(a, 2);
        probe::dcl_tex(a, 0, d, probe::RET_FLOAT);
        probe::dcl_sampler(a, 0, cmp);
        let s = Opnd::src(reg::SAMPLER, &[0], "x");
        let ops = match op {
            "ld" => vec![r(0, "xyzw"), rs(1, "xyzw"), t(0, "xyzw")],
            "sample_c" => vec![r(0, "xyzw"), rs(1, "xyzw"), t(0, "xyzw"), s, Opnd::imm1(0)],
            _ => vec![r(0, "xyzw"), rs(1, "xyzw"), t(0, "xyzw"), s],
        };
        a.ins(op, &ops).ins("mov", &[o(0, "xyzw"), rs(0, "xyzw")]);
    })
}
