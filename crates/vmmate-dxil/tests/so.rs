//! DXIL stream output (docs/designs/d3d12-streamout.md 4.2): the SO mesh functions of DXC-built
//! probes (tests/so/so.hlsl, rebuilt by tests/so/build.sh). Declarations are built as the
//! runtime resolves them, on output signature (OSG1) registers and absolute lanes looked up by
//! semantic. `VMM_SO_DUMP=<dir>` writes the generated Metal sources there.

use vmmate_dxil::msl::gs::{
    InputTopology, ObjectConfig, PullAttribute, SoLayout, translate_so_mesh,
    translate_so_passthrough, translate_vs_object,
};
use vmmate_dxil::{Options, Shader, Translated};

const GAP: u8 = 0xff;

fn bytes(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/tests/so/so-{name}.cso",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

fn shader(name: &str) -> Shader {
    vmmate_dxil::parse(&bytes(name)).unwrap()
}

/// The OSG1 register and first lane of output `semantic` `index` of probe `name`.
fn reg(name: &str, semantic: &str, index: u32) -> (u8, u8) {
    let b = bytes(name);
    let c = vmmate_dxbc::Container::parse(&b).unwrap();
    let e = c
        .output_signature()
        .unwrap()
        .into_iter()
        .find(|e| e.semantic.eq_ignore_ascii_case(semantic) && e.semantic_index == index)
        .unwrap_or_else(|| panic!("{name} has no output {semantic}{index}"));
    (e.register as u8, e.mask.trailing_zeros() as u8)
}

/// A declaration entry of `count` lanes from `lane` (relative to the element) of output
/// `semantic` `index` of probe `name`, in target `slot`.
fn entry(
    name: &str,
    semantic: &str,
    index: u32,
    lane: u8,
    count: u8,
    slot: u8,
) -> (u8, u8, u8, u8) {
    let (r, l) = reg(name, semantic, index);
    (r, l + lane, count, slot)
}

fn dump(name: &str, t: &Translated) {
    if let Ok(dir) = std::env::var("VMM_SO_DUMP") {
        std::fs::write(format!("{dir}/{name}.metal"), &t.source).unwrap();
    }
}

fn has(t: &Translated, s: &str) {
    assert!(t.source.contains(s), "missing {s:?} in\n{}", t.source);
}

fn lacks(t: &Translated, s: &str) {
    assert!(!t.source.contains(s), "unexpected {s:?} in\n{}", t.source);
}

/// What every SO mesh function binds, by origin mode.
fn common(t: &Translated, origin: bool, slots: &[u32]) {
    assert_eq!(t.entry, "gs_mesh");
    assert_eq!(t.threads_per_group, [1, 1, 1]);
    has(t, "struct VmmSoDraw {");
    has(t, "constant VmmSoDraw &vmm_sod [[buffer(8)]]");
    has(t, "device atomic_uint *vmm_sost [[buffer(9)]]");
    for b in slots {
        has(t, &format!("device uint *vmm_so{b} [[buffer({b})]]"));
        has(
            t,
            &format!("device atomic_uint *vmm_soc{b} [[buffer({})]]", 4 + b),
        );
    }
    if origin {
        has(t, "device const uint *vmm_soorg [[buffer(10)]]");
        has(t, "VmmSoDraw vmm_sd = vmm_sod;");
    } else {
        lacks(t, "vmm_soorg");
    }
    has(t, "uint k = vmm_k;");
}

fn rasterized(t: &Translated, yes: bool) {
    if yes {
        has(t, "vmm_m.set_vertex(i, out);");
        has(
            t,
            "vmm_m.set_primitive_count(vmm_sod.cull != 0u ? 0u : vmm_e.np);",
        );
    } else {
        lacks(t, "vmm_m.set_vertex(i, out);");
        lacks(t, "vmm_m.set_primitive_count(vmm_sod.cull");
    }
}

/// gs_fixed and gs_varying over a triangle list, gs_points over a point list: one- and two-slot
/// declarations with a gap and partial lanes, rasterized or not, in both origin modes.
#[test]
fn gs_stream_output_meshes() {
    let vs = shader("vs_main");
    let opts = Options::default();
    for (gs, t) in [
        ("gs_fixed", InputTopology::TriangleList),
        ("gs_varying", InputTopology::TriangleList),
        ("gs_points", InputTopology::PointList),
    ] {
        let g = shader(gs);
        let one = [
            entry(gs, "SV_Position", 0, 0, 4, 0),
            entry(gs, "COLOR", 0, 1, 3, 0),
        ];
        let two = [
            entry(gs, "SV_Position", 0, 0, 4, 0),
            (GAP, 0, 2, 0),
            entry(gs, "TEXCOORD", 0, 1, 1, 1),
            entry(gs, "COLOR", 0, 0, 4, 1),
        ];
        for origin in [false, true] {
            for rast in [true, false] {
                let so = SoLayout::new(&one, [0; 4], rast).unwrap();
                let m = translate_so_mesh(&g, &vs, &opts, t, &so, origin).unwrap();
                dump(&format!("{gs}-one-o{}-r{}", origin as u8, rast as u8), &m);
                common(&m, origin, &[0]);
                rasterized(&m, rast);
                lacks(&m, "vmm_so1");
                has(&m, "uint gsi = vmm_gsi;");
                has(&m, "vmm_so0[a + 0u] = as_type<uint>(o[0].x);");
                has(&m, "vmm_so0[a + 3u] = as_type<uint>(o[0].w);");
                has(&m, "vmm_so0[a + 4u] = as_type<uint>(o[1].y);");
                has(&m, "vmm_so0[a + 6u] = as_type<uint>(o[1].w);");
                has(&m, "vmm_emit(vmm_e, vmm_o);");

                let so = SoLayout::new(&two, [32, 24, 0, 0], rast).unwrap();
                let m = translate_so_mesh(&g, &vs, &opts, t, &so, origin).unwrap();
                dump(&format!("{gs}-two-o{}-r{}", origin as u8, rast as u8), &m);
                common(&m, origin, &[0, 1]);
                rasterized(&m, rast);
                has(&m, "uint a = (vmm_sb0 + (p * ");
                has(&m, "vmm_so0[a + 3u] = as_type<uint>(o[0].w);");
                lacks(&m, "vmm_so0[a + 4u]");
                has(&m, "vmm_so1[a + 0u] = as_type<uint>(o[2].y);");
                has(&m, "vmm_so1[a + 1u] = as_type<uint>(o[1].x);");
                has(&m, "vmm_so1[a + 4u] = as_type<uint>(o[1].w);");
            }
        }
    }
}

/// The GS's stream-0 elements hold every entry, and the draw must feed the GS's primitive.
#[test]
fn gs_stream_output_refusals() {
    let vs = shader("vs_main");
    let g = shader("gs_fixed");
    let opts = Options::default();
    let ok = SoLayout::new(&[entry("gs_fixed", "COLOR", 0, 0, 4, 0)], [0; 4], true).unwrap();
    assert!(translate_so_mesh(&g, &vs, &opts, InputTopology::PointList, &ok, false).is_err());
    assert!(translate_so_mesh(&g, &vs, &opts, InputTopology::TriangleList, &ok, false).is_ok());
    for bad in [(3u8, 0u8, 1u8, 0u8), (2, 1, 2, 0), (2, 2, 1, 0)] {
        let so = SoLayout::new(&[bad], [0; 4], true).unwrap();
        let e =
            translate_so_mesh(&g, &vs, &opts, InputTopology::TriangleList, &so, false).unwrap_err();
        assert!(
            e.to_string().contains("no packed stream-0 output element"),
            "{bad:?}: {e}"
        );
    }
}

fn object(name: &str, t: InputTopology) -> Translated {
    let opts = Options::default();
    let plain = vmmate_dxil::translate(&bytes(name), &opts).unwrap();
    let cfg = ObjectConfig {
        topology: t,
        attributes: plain
            .vertex_inputs
            .iter()
            .map(|v| PullAttribute {
                attribute: v.attribute,
                format: 31,
                slot: 0,
                offset: 0,
                step: 0,
            })
            .collect(),
        index_slot: 1,
        gs_instances: 1,
    };
    translate_vs_object(&shader(name), &opts, &cfg).unwrap()
}

/// VS-only stream output: the vertex shader's primitives through, one GS instance, the payload
/// as the object function writes it; vs_packed's TEXCOORD0 (.xy) and TEXCOORD1 (.zw) share one
/// signature register and land on their own rows.
#[test]
fn vs_stream_output_passthrough() {
    let opts = Options::default();
    let vs = shader("vs_main");
    let decl = [
        entry("vs_main", "SV_Position", 0, 0, 4, 0),
        entry("vs_main", "VID", 0, 0, 1, 0),
        entry("vs_main", "TEXCOORD", 0, 0, 2, 1),
    ];
    for (t, vpp, topo) in [
        (InputTopology::TriangleList, 3, "triangle"),
        (InputTopology::TriangleStrip, 3, "triangle"),
        (InputTopology::LineStrip, 2, "line"),
        (InputTopology::PointList, 1, "point"),
    ] {
        let o = object("vs_main", t);
        for origin in [false, true] {
            for rast in [true, false] {
                let so = SoLayout::new(&decl, [0; 4], rast).unwrap();
                let m = translate_so_passthrough(&vs, &opts, t, &so, origin).unwrap();
                dump(
                    &format!("vs_main-{t:?}-o{}-r{}", origin as u8, rast as u8),
                    &m,
                );
                common(&m, origin, &[0, 1]);
                rasterized(&m, rast);
                assert_eq!(m.payload_bytes, o.payload_bytes, "{t:?}");
                let payload = o.source.split("struct VmmPayload").nth(1).unwrap();
                let payload = &payload[..payload.find("};").unwrap()];
                has(&m, &format!("struct VmmPayload{payload}}};"));
                has(&o, "vmm_dead ? 4294967295u : vmm_g");
                has(&m, "vmm_p.g[vmm_k] == 4294967295u");
                has(&m, &format!("metal::topology::{topo}> vmm_m"));
                has(&m, "uint gsi = 0u;");
                has(&m, &format!("for (uint vi = 0u; vi < {vpp}u; vi++)"));
                has(&m, "vmm_so0[a + 4u] = as_type<uint>(o[3].x);");
                has(&m, "vmm_so1[a + 1u] = as_type<uint>(o[1].y);");
                if rast {
                    has(&m, "float4 o1_0 [[user(texcoord0)]];");
                    has(&m, "out.vmm_pos = o[0];");
                    has(&m, "uint4 o3_0 [[user(vid0)]];");
                }
                if t == InputTopology::PointList && rast {
                    has(&m, "out.vmm_point_size = 1.0;");
                }
            }
        }
    }

    let vs = shader("vs_packed");
    let o = object("vs_packed", InputTopology::TriangleList);
    let (r0, l0) = reg("vs_packed", "TEXCOORD", 0);
    let (r1, l1) = reg("vs_packed", "TEXCOORD", 1);
    assert_eq!((r0, l0, r1, l1), (1, 0, 1, 2), "DXC packs both into r1");
    let so = SoLayout::new(
        &[
            entry("vs_packed", "TEXCOORD", 1, 0, 2, 0),
            entry("vs_packed", "TEXCOORD", 0, 0, 2, 0),
        ],
        [0; 4],
        true,
    )
    .unwrap();
    for origin in [false, true] {
        let m =
            translate_so_passthrough(&vs, &opts, InputTopology::TriangleList, &so, origin).unwrap();
        dump(&format!("vs_packed-o{}", origin as u8), &m);
        common(&m, origin, &[0]);
        assert_eq!(m.payload_bytes, o.payload_bytes);
        has(&m, "vmm_so0[a + 0u] = as_type<uint>(o[2].x);");
        has(&m, "vmm_so0[a + 1u] = as_type<uint>(o[2].y);");
        has(&m, "vmm_so0[a + 2u] = as_type<uint>(o[1].x);");
        has(&m, "vmm_so0[a + 3u] = as_type<uint>(o[1].y);");
        lacks(&m, "o[1].z");
        has(&m, "[[user(texcoord1)]]");
        has(&o, "vmm_p.v[vmm_k][vmm_j][2] = out.o2_0;");
    }
}

/// Adjacency topologies, non-vertex shaders and entries outside every element are refused.
#[test]
fn vs_stream_output_refusals() {
    let opts = Options::default();
    let vs = shader("vs_packed");
    let ok = SoLayout::new(
        &[entry("vs_packed", "SV_Position", 0, 0, 4, 0)],
        [0; 4],
        true,
    )
    .unwrap();
    for t in [
        InputTopology::TriangleListAdj,
        InputTopology::LineListAdj,
        InputTopology::LineStripAdj,
    ] {
        assert!(
            translate_so_passthrough(&vs, &opts, t, &ok, false).is_err(),
            "{t:?}"
        );
    }
    assert!(
        translate_so_passthrough(
            &shader("gs_fixed"),
            &opts,
            InputTopology::TriangleList,
            &ok,
            false
        )
        .is_err()
    );
    for bad in [(1u8, 1u8, 2u8, 0u8), (2, 0, 1, 0), (1, 0, 3, 0)] {
        let so = SoLayout::new(&[bad], [0; 4], true).unwrap();
        let e = translate_so_passthrough(&vs, &opts, InputTopology::TriangleList, &so, false)
            .unwrap_err();
        assert!(
            e.to_string().contains("no packed stream-0 output element"),
            "{bad:?}: {e}"
        );
    }
}

/// Fixed output per invocation (D3D's order across invocations through fixed placement): one
/// triangle from gs_fixed, a two-triangle strip from gs_points, none for gs_varying (its output
/// depends on SV_PrimitiveID).
#[test]
fn fixed_primitives_of_the_probes() {
    use vmmate_dxil::msl::gs::fixed_primitives;
    assert_eq!(fixed_primitives(&shader("gs_fixed")).unwrap(), Some(1));
    assert_eq!(fixed_primitives(&shader("gs_points")).unwrap(), Some(2));
    assert_eq!(fixed_primitives(&shader("gs_varying")).unwrap(), None);
    assert!(fixed_primitives(&shader("vs_main")).is_err());
}
