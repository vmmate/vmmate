//! DXIL tessellation (docs/designs/d3d12.md 12.22): declared state and the four translated
//! stages of a draw. tests/tess holds DXC builds of gpu.hlsl (build.sh).

use vmmate_dxil::meta::TessDomain;
use vmmate_dxil::msl::gs::{InputTopology, ObjectConfig, PullAttribute};
use vmmate_dxil::msl::tess::{
    tess_shape, translate_ds, translate_hs_kernel, translate_pc_kernel, translate_vs_kernel,
};

fn shader(name: &str) -> vmmate_dxil::Shader {
    let p = format!("{}/tests/tess/{name}", env!("CARGO_MANIFEST_DIR"));
    vmmate_dxil::parse(&std::fs::read(&p).unwrap()).unwrap()
}

#[test]
fn hull_and_domain_state() {
    let hs = shader("hs_tri.cso");
    let st = hs.info.hs_state().expect("HS state");
    assert_eq!(
        (
            st.input_cps,
            st.output_cps,
            st.domain,
            st.partitioning,
            st.output,
            st.max_factor
        ),
        (3, 3, TessDomain::Tri, 1, 3, 64.0)
    );
    assert!(hs.info.patch_constant_function.is_some());
    let q = shader("hs_quad.cso").info.hs_state().unwrap();
    assert_eq!(
        (q.domain, q.partitioning, q.input_cps),
        (TessDomain::Quad, 3, 4)
    );
    // [maxtessfactor(15.5)] is a float, not truncated to 15
    let m = shader("hs_tri_maxf.cso").info.hs_state().unwrap();
    assert_eq!((m.max_factor, m.partitioning), (15.5, 3));
    let ds = shader("ds_quad.cso").info.ds_state().unwrap();
    assert_eq!((ds.domain, ds.input_cps), (TessDomain::Quad, 4));
    // out-of-range values are refused before anything is sized from them
    for (k, bad) in [(1, 0), (1, 33), (2, 33), (3, 7), (4, 9), (5, 0)] {
        let mut i = hs.info.clone();
        if let Some((_, v)) = i.stage_state.iter_mut().find(|(t, _)| *t == 3) {
            v[k] = bad;
        }
        assert_eq!(i.hs_state(), None, "value {bad} at {k}");
    }
}

fn cfg() -> ObjectConfig {
    ObjectConfig {
        topology: InputTopology::PointList,
        attributes: vec![
            PullAttribute {
                attribute: 0,
                format: 29,
                slot: 0,
                offset: 0,
                step: 0,
            },
            PullAttribute {
                attribute: 1,
                format: 31,
                slot: 0,
                offset: 8,
                step: 0,
            },
        ],
        index_slot: 1,
        gs_instances: 1,
    }
}

#[test]
fn tri_and_quad_draws_translate() {
    let opts = vmmate_dxil::Options::default();
    let vs = shader("vs.cso");
    for (h, d, quad) in [
        ("hs_tri.cso", "ds_tri.cso", false),
        ("hs_quad.cso", "ds_quad.cso", true),
    ] {
        let hs = shader(h);
        let ds = shader(d);
        let s = tess_shape(&vs, &hs, &ds).unwrap();
        assert_eq!((s.vs_regs, s.cp_regs), (2, 2));
        assert_eq!(s.pc_regs, if quad { 4 + 2 + 1 } else { 3 + 1 + 1 });
        let v = translate_vs_kernel(&vs, &hs, &ds, &opts, &cfg()).unwrap();
        assert!(v.source.contains("kernel void tess_vs("), "{}", v.source);
        assert!(!v.source.contains("[[stage_in]]"));
        let c = translate_hs_kernel(&vs, &hs, &ds, &opts).unwrap();
        assert!(c.source.contains("kernel void tess_hs("), "{}", c.source);
        let p = translate_pc_kernel(&vs, &hs, &ds, &opts).unwrap();
        assert!(p.source.contains("vmm_tf["), "{}", p.source);
        let o = translate_ds(&vs, &hs, &ds, &opts).unwrap();
        let patch = if quad {
            "[[patch(quad, 4)]] vertex"
        } else {
            "[[patch(triangle, 3)]] vertex"
        };
        assert!(o.source.contains(patch), "{}", o.source);
        assert!(o.vertex_inputs.is_empty());
        if let Ok(dir) = std::env::var("VMM_TESS_DUMP") {
            for (n, t) in [("vs", &v), ("hs", &c), ("pc", &p), ("ds", &o)] {
                std::fs::write(format!("{dir}/{h}-{n}.metal"), &t.source).unwrap();
            }
        }
    }
    // mismatched domains are refused
    assert!(tess_shape(&vs, &shader("hs_tri.cso"), &shader("ds_quad.cso")).is_err());
}

/// A hull or domain shader alone translates (pipeline creation's check) and lists the
/// constant buffer both hull functions read once.
#[test]
fn stages_alone_describe_their_bindings() {
    let opts = vmmate_dxil::Options::default();
    let h = vmmate_dxil::msl::tess::describe(&shader("hs_tri.cso"), &opts).unwrap();
    assert_eq!(h.constant_buffers.len(), 1);
    let d = vmmate_dxil::msl::tess::describe(&shader("ds_quad.cso"), &opts).unwrap();
    assert_eq!(d.constant_buffers.len(), 1);
    assert!(vmmate_dxil::msl::tess::describe(&shader("vs.cso"), &opts).is_err());
    // a hull shader outside a tessellated draw is refused by the plain translator
    assert!(vmmate_dxil::msl::translate_shader(&shader("hs_tri.cso"), &opts).is_err());
}
