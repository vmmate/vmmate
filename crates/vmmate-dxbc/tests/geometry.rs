//! Geometry shaders as Metal object + mesh functions (msl/gs.rs): declarations, the emitted
//! MSL's structure, and the cases that must be refused. Pixel checks are in
//! crates/vmmate-gpu/tests/geometry.rs.

use vmmate_dxbc::ShaderKind::{Geometry, Vertex};
use vmmate_dxbc::asm::*;
use vmmate_dxbc::msl::TranslateError;
use vmmate_dxbc::msl::gs::{
    self, InputTopology, ObjectConfig, PayloadShape, PullAttribute, describe, gs_info,
};
use vmmate_dxbc::opcodes::reg;

fn io() -> [Sig<'static>; 2] {
    [
        Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
        Sig::f("COLOR", 0, 0, 1, 0xf),
    ]
}

/// A triangle -> triangle strip GS with `emit_then_cut` style control flow: emits its three
/// vertices, cuts, `instances` GS instances, vPrimitiveID and vGSInstanceID read.
fn gs(instances: u32, maxv: u32) -> Vec<u8> {
    let mut a = Asm::new(Geometry, 5, 0);
    a.insc("dcl_gs_input_primitive", 3, &[])
        .insc("dcl_gs_output_primitive_topology", 5, &[])
        .full("dcl_max_output_vertex_count", 0, &[], &[], &[maxv]);
    if instances > 1 {
        a.full("dcl_gs_instance_count", 0, &[], &[], &[instances]);
    }
    a.full("dcl_temps", 0, &[], &[], &[1]).ins(
        "iadd",
        &[
            r(0, "x"),
            Opnd::scalar(reg::INPUT_PRIMITIVEID, &[]),
            Opnd::scalar(reg::INPUT_GS_INSTANCE_ID, &[]),
        ],
    );
    for i in 0..3 {
        a.ins(
            "mov",
            &[o(0, "xyzw"), Opnd::src(reg::INPUT, &[i, 0], "xyzw")],
        )
        .ins(
            "mov",
            &[o(1, "xyzw"), Opnd::src(reg::INPUT, &[i, 1], "xyzw")],
        )
        .ins("emit", &[]);
    }
    a.ins("cut", &[]).ins("ret", &[]);
    shader(&io(), &io(), &a)
}

/// vs_4_0 pass-through: POSITION float2 at v0, COLOR at v1.
fn vs() -> Vec<u8> {
    let mut a = Asm::new(Vertex, 4, 0);
    a.ins("mov", &[o(0, "xy"), v(0, "xyxx")])
        .ins("mov", &[o(0, "zw"), Opnd::immf([0.0, 0.0, 0.0, 1.0])])
        .ins("mov", &[o(1, "xyzw"), v(1, "xyzw")])
        .ins("ret", &[]);
    shader(
        &[
            Sig::f("POSITION", 0, 0, 0, 0x3),
            Sig::f("COLOR", 0, 0, 1, 0xf),
        ],
        &io(),
        &a,
    )
}

#[test]
fn declarations_are_read() {
    let i = gs_info(&gs(4, 3)).unwrap();
    assert_eq!(
        (
            i.input_vertices,
            i.output_class,
            i.max_vertices,
            i.instances,
            i.outputs
        ),
        (3, 3, 3, 4, 2)
    );
    let (t, info) = describe(&gs(1, 3)).unwrap();
    assert_eq!(info.instances, 1);
    assert_eq!(t.entry, "gs_mesh");
}

#[test]
fn mesh_function_links_inputs_and_lists_strips() {
    let t = gs::translate_gs_mesh(&gs(2, 3), &vs(), InputTopology::TriangleStrip).unwrap();
    let s = &t.source;
    for want in [
        "[[mesh]] void gs_mesh(mesh<VmmV, void, 3, 1, topology::triangle> vmm_m",
        "v[j][1].x = vmm_p.v[k][j][1].x;",
        "v[j][0].w = vmm_p.v[k][j][0].w;",
        "vmm_emit(vmm_e, o);",
        "e.idx[e.np * 3u + 1u] = ushort(odd ? n : n - 1u);",
        "uint gsi = vmm_tg - k * 2u;",
        "as_type<float4>(uint4(vmm_primid, 0u, 0u, 0u))",
        "as_type<float4>(uint4(vmm_gsi, 0u, 0u, 0u))",
        "float4 out1_color0 [[user(color0)]];",
        "vmm_m.set_primitive_count(vmm_e.np);",
    ] {
        assert!(s.contains(want), "{want:?} missing in\n{s}");
    }
}

#[test]
fn object_function_pulls_vertices() {
    let cfg = ObjectConfig {
        topology: InputTopology::TriangleStrip,
        attributes: vec![
            PullAttribute {
                attribute: 0,
                format: 29, // float2
                slot: 0,
                offset: 0,
                step: 0,
            },
            PullAttribute {
                attribute: 1,
                format: 42, // uchar4 normalized BGRA
                slot: 1,
                offset: 4,
                step: 2,
            },
        ],
        index_slot: 2,
        gs_instances: 3,
    };
    let t = gs::translate_vs_object(&vs(), &cfg).unwrap();
    let s = &t.source;
    for want in [
        "[[object]] void vs_object(",
        "device const uint *vmm_ib [[buffer(2)]]",
        "seq = prim + (par != 0u && j != 0u ? 3u - j : j);",
        "if (vmm_ib[vmm_d.cuts_at + mid] < prim) {",
        "bool vmm_in = vmm_a64 + 4ul <= ulong(vmm_d.vb_bytes[1]);",
        "uint vmm_e = vmm_d.start_instance + inst / 2u;",
        "float4 vmm_val = float4((float(((vmm_w0 >> 16u) & 0xffu)) / 255.0)",
        "vmm_mgp.set_threadgroups_per_grid(uint3(count * 3u, 1u, 1u));",
    ] {
        assert!(s.contains(want), "{want:?} missing in\n{s}");
    }
    let shape = PayloadShape::for_draw(&vs(), InputTopology::TriangleStrip).unwrap();
    assert_eq!((shape.vertices, shape.registers), (3, 2));
    assert_eq!(t.threads_per_group, Some([shape.object_threads(), 1, 1]));
}

#[test]
fn unsupported_cases_are_refused() {
    // a point topology feeding a triangle GS
    match gs::translate_gs_mesh(&gs(1, 3), &vs(), InputTopology::PointList) {
        Err(TranslateError::Unsupported(m)) => assert!(m.contains("feeds 1 vertices"), "{m}"),
        r => panic!("{r:?}"),
    }
    // more vertices than a Metal mesh holds
    match gs_info(&gs(1, 300)) {
        Err(TranslateError::Unsupported(m)) => assert!(m.contains("maxvertexcount 300"), "{m}"),
        r => panic!("{r:?}"),
    }
    assert_eq!(
        InputTopology::from_d3d(13),
        None,
        "triangle strip with adjacency"
    );
    // a GS is no longer refused by the plain entry point's caller, only by translate()
    assert!(vmmate_dxbc::msl::translate(&gs(1, 3)).is_err());
}

/// fxc lists vPrim in a geometry shader's input signature as SV_PrimitiveID without a
/// register (0xffffffff): accepted, not linked (FFXIV's volume shaders).
#[test]
fn primitive_id_input_without_a_register() {
    let mut a = Asm::new(Geometry, 5, 0);
    a.insc("dcl_gs_input_primitive", 3, &[])
        .insc("dcl_gs_output_primitive_topology", 5, &[])
        .full("dcl_max_output_vertex_count", 0, &[], &[], &[3]);
    for i in 0..3 {
        a.ins(
            "mov",
            &[o(0, "xyzw"), Opnd::src(reg::INPUT, &[i, 0], "xyzw")],
        )
        .ins("emit", &[]);
    }
    a.ins("ret", &[]);
    let ins = [
        Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
        Sig("SV_PrimitiveID", 0, sv::PRIMITIVE_ID, 1, u32::MAX, 0x1),
    ];
    let b = shader(&ins, &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)], &a);
    describe(&b).unwrap();
    gs::translate_gs_mesh(&b, &vs(), InputTopology::TriangleList).unwrap();
}
