//! Mesh / amplification shader limits (security review 2026-10-28, finding 6): DispatchMesh
//! grid clamped to D3D's limits, its barrier only in uniform control flow, payload sizes
//! within Metal's 16 KiB and linked between the stages.

use std::path::PathBuf;

use vmmate_dxil::msl::{Binding, MAX_PAYLOAD, Translated, check_payload_link};
use vmmate_dxil::{Options, translate};

fn file(rel: &str) -> Vec<u8> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join(rel);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn root(bytes: &[u8]) -> Options {
    let c = vmmate_dxil::container::Container::parse(bytes).unwrap();
    let layout = match c.root_signature() {
        Some(r) => vmmate_dxil::rootsig::parse_rts0(r).unwrap(),
        None => vmmate_dxil::rootsig::synthesize(&vmmate_dxil::parse(bytes).unwrap().info),
    };
    Options {
        binding: Binding::Root(layout),
        ..Default::default()
    }
}

fn mesh_sample(name: &str) -> Translated {
    let b = file(&format!(
        "corpus/mesh/Samples__Desktop__D3D12MeshShaders__src__{name}.cso"
    ));
    translate(&b, &root(&b)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

#[test]
fn dispatch_mesh_grid_is_clamped() {
    let t = mesh_sample("MeshletCull__MeshletAS.hlsl.main.as_6_5");
    assert!(t.source.contains("uint3(65535u)"), "{}", t.source);
    assert!(t.source.contains("> 4194304ul"), "{}", t.source);
}

#[test]
fn divergent_dispatch_mesh_is_refused() {
    let b = file("hostile/as_divergent_dispatch.cso");
    let e = translate(&b, &root(&b)).unwrap_err();
    assert!(e.to_string().contains("divergent"), "{e}");
}

#[test]
fn oversized_payload_is_refused() {
    let b = file("hostile/as_payload_20000.cso");
    let e = translate(&b, &root(&b)).unwrap_err();
    assert!(e.to_string().contains("payload"), "{e}");
}

#[test]
fn payload_sizes_are_reported_and_linked() {
    for (a, m) in [
        (
            "MeshletCull__MeshletAS.hlsl.main.as_6_5",
            "MeshletCull__MeshletMS.hlsl.main.ms_6_5",
        ),
        (
            "DynamicLOD__MeshletAS.hlsl.main.as_6_5",
            "DynamicLOD__MeshletMS.hlsl.main.ms_6_5",
        ),
    ] {
        let a = mesh_sample(a);
        let m = mesh_sample(m);
        assert!(a.payload_bytes > 0 && a.payload_bytes <= MAX_PAYLOAD);
        assert!(m.payload_bytes > 0 && m.payload_bytes <= a.payload_bytes);
        check_payload_link(Some(&a), &m).unwrap();
        // a mesh shader reading more than the amplification shader writes
        let mut small = a.clone();
        small.payload_bytes = m.payload_bytes - 1;
        assert!(check_payload_link(Some(&small), &m).is_err());
        // a payload-reading mesh shader needs its amplification stage
        assert!(check_payload_link(None, &m).is_err());
    }
    // no payload: no amplification stage needed
    let m = mesh_sample("MeshletRender__MeshletMS.hlsl.main.ms_6_5");
    assert_eq!(m.payload_bytes, 0);
    check_payload_link(None, &m).unwrap();
}

/// D24/D16 constant depth bias on mesh draws: every translated mesh function adds the float
/// at buffer(MESH_ZBIAS_SLOT) to each vertex's NDC depth (the executor binds 0.0 without one).
#[test]
fn mesh_functions_take_the_constant_depth_bias() {
    let t = mesh_sample("MeshletRender__MeshletMS.hlsl.main.ms_6_5");
    let slot = vmmate_dxil::msl::MESH_ZBIAS_SLOT;
    assert!(
        t.source
            .contains(&format!("constant float &vmm_zbias [[buffer({slot})]]")),
        "{}",
        t.source
    );
    assert!(t.source.contains("v.vmm_pos.z += vmm_zbias * v.vmm_pos.w;"));
    // an object function has no vertices
    let a = mesh_sample("MeshletCull__MeshletAS.hlsl.main.as_6_5");
    assert!(!a.source.contains("vmm_zbias"));
}
