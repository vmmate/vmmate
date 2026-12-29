//! DXIL geometry shaders (docs/designs/d3d12.md 12.17): their declared state. tests/gs/ holds
//! DXC builds of the DirectX-Graphics-Samples nBodyGravity particle shaders (MIT; see
//! tests/corpus/dgs/LICENSE).

fn info(name: &str) -> vmmate_dxil::meta::ShaderInfo {
    let p = format!("{}/tests/gs/{name}", env!("CARGO_MANIFEST_DIR"));
    let bytes = std::fs::read(&p).unwrap();
    vmmate_dxil::parse(&bytes).unwrap().info
}

#[test]
fn nbody_gs_state() {
    let s = info("nbody-GSParticleDraw.cso")
        .gs_state()
        .expect("GS state");
    assert_eq!(
        (
            s.input,
            s.max_vertices,
            s.stream_mask,
            s.topology,
            s.instances
        ),
        (1, 4, 1, 5, 1),
        "point in, 4 vertices, stream 0, triangle strip, one instance"
    );
    assert_eq!(s.input_vertices(), Some(1));
    assert_eq!(info("nbody-VSParticleDraw.cso").gs_state(), None);
}

#[test]
fn gs_state_outside_d3d_limits_is_refused() {
    let mut i = info("nbody-GSParticleDraw.cso");
    for (k, bad) in [
        (1, 0),
        (1, 1025),
        (4, 33),
        (3, 2),
        (2, 0x10),
        (1, -1),
        (0, 0),
        (0, 4),
        (0, 5),
        (0, 40),
        (0, -1),
    ] {
        let mut j = i.clone();
        if let Some((_, v)) = j.stage_state.iter_mut().find(|(t, _)| *t == 1) {
            v[k] = bad;
        }
        assert_eq!(j.gs_state(), None, "value {bad} at {k}");
    }
    i.stage_state.clear();
    assert_eq!(i.gs_state(), None);
}

fn shader(name: &str) -> vmmate_dxil::Shader {
    let p = format!("{}/tests/gs/{name}", env!("CARGO_MANIFEST_DIR"));
    vmmate_dxil::parse(&std::fs::read(&p).unwrap()).unwrap()
}

/// nBodyGravity's particle pipeline as an object + mesh pair (point list in, a quad per
/// point out): the object function pulls the COLOR attribute and reads SV_VertexID, the mesh
/// function links POSITION / COLOR by semantic and emits a 4-vertex strip.
#[test]
fn nbody_translates_as_object_and_mesh() {
    use vmmate_dxil::msl::gs::{
        InputTopology, ObjectConfig, PullAttribute, payload_shape, translate_gs_mesh,
        translate_vs_object,
    };
    let vs = shader("nbody-VSParticleDraw.cso");
    let gs = shader("nbody-GSParticleDraw.cso");
    let opts = vmmate_dxil::Options::default();
    let t = InputTopology::PointList;
    let shape = payload_shape(&vs, t).unwrap();
    assert_eq!((shape.vertices, shape.registers), (1, 2), "POSITION, COLOR");
    let cfg = ObjectConfig {
        topology: t,
        attributes: vec![PullAttribute {
            attribute: 0,
            format: 31, // MTLVertexFormatFloat4
            slot: 0,
            offset: 0,
            step: 0,
        }],
        index_slot: 1,
        gs_instances: 1,
    };
    let o = translate_vs_object(&vs, &opts, &cfg).unwrap();
    assert_eq!(o.entry, "vs_object");
    assert_eq!(o.threads_per_group[0], shape.object_threads());
    assert_eq!(o.payload_bytes, shape.bytes());
    assert!(
        o.source.contains("[[object]] void vs_object("),
        "{}",
        o.source
    );
    assert!(!o.source.contains("[[stage_in]]"));
    let m = translate_gs_mesh(&gs, Some(&vs), &opts, Some(t)).unwrap();
    assert_eq!(m.entry, "gs_mesh");
    assert!(m.source.contains("vmm_emit(vmm_e, vmm_o);"), "{}", m.source);
    assert!(m.source.contains("metal::topology::triangle"));
    let alone = translate_gs_mesh(&gs, None, &opts, None).unwrap();
    assert_eq!(alone.resources, m.resources);
    if let Ok(dir) = std::env::var("VMM_GS_DUMP") {
        std::fs::write(format!("{dir}/vs_object.metal"), &o.source).unwrap();
        std::fs::write(format!("{dir}/gs_mesh.metal"), &m.source).unwrap();
    }
    // the draw must feed the GS's primitive
    assert!(translate_gs_mesh(&gs, Some(&vs), &opts, Some(InputTopology::TriangleList)).is_err());
}
