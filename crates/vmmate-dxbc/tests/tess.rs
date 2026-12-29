//! DXBC tessellation (docs/designs/d3d12.md 12.24): declared state and the four translated
//! stages of a draw, on fxc bytecode from Wine's d3d11 tests (tests/tess/README.md).

use vmmate_dxbc::msl::gs::{InputTopology, ObjectConfig, PullAttribute};
use vmmate_dxbc::msl::tess::{
    describe, tess_info, translate_ds, translate_hs_kernel, translate_pc_kernel,
    translate_vs_kernel,
};

fn f(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/tests/tess/{name}.dxbc",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

/// `bytes` with one token replaced (`from` -> `to`) and the container checksum redone.
fn patched(bytes: &[u8], from: u32, to: u32) -> Vec<u8> {
    let mut b = bytes.to_vec();
    let at = b
        .windows(4)
        .position(|w| w == from.to_le_bytes())
        .expect("token");
    b[at..at + 4].copy_from_slice(&to.to_le_bytes());
    let sum = vmmate_dxbc::checksum::dxbc(&b[20..]);
    b[4..20].copy_from_slice(&sum);
    b
}

fn cfg(attrs: u32) -> ObjectConfig {
    ObjectConfig {
        topology: InputTopology::PointList,
        attributes: (0..attrs)
            .map(|a| PullAttribute {
                attribute: a,
                format: 30, // float4
                slot: 0,
                offset: 16 * a,
                step: 0,
            })
            .collect(),
        index_slot: 1,
        gs_instances: 1,
    }
}

#[test]
fn quad_hull_without_control_point_phase() {
    let (vs, hs, ds) = (f("vs_default"), f("hs_quad_ccw"), f("ds_quad"));
    let i = tess_info(&vs, &hs, &ds).unwrap();
    assert_eq!(
        (
            i.input_cps,
            i.output_cps,
            i.domain,
            i.partitioning,
            i.clockwise
        ),
        (4, 4, 3, 1, false)
    );
    assert_eq!((i.vs_regs, i.cp_regs, i.pc_regs), (1, 1, 6));
    assert!(tess_info(&vs, &f("hs_quad_cw"), &ds).unwrap().clockwise);
    let v = translate_vs_kernel(&vs, &hs, &ds, &cfg(1)).unwrap();
    assert!(v.source.contains("kernel void tess_vs("), "{}", v.source);
    assert!(
        v.source
            .contains("vmm_cpin[vmm_t * 1u + 0u].xyzw = o[0].xyzw;"),
        "{}",
        v.source
    );
    // pass-through: output point i is input point i
    let h = translate_hs_kernel(&vs, &hs, &ds).unwrap();
    assert!(
        h.source
            .contains("o[r] = vmm_cpin[(vmm_pg * 4u + min(vmm_i, 3u)) * 1u + r]"),
        "{}",
        h.source
    );
    // six fork phases (one per factor), factors from o0.x..o5.x
    let p = translate_pc_kernel(&vs, &hs, &ds).unwrap();
    assert_eq!(
        p.source.matches("static void vmm_phase").count(),
        6,
        "{}",
        p.source
    );
    for k in 0..6 {
        assert!(
            p.source
                .contains(&format!("vmm_tf[vmm_t * 6u + {k}u] = half("))
        );
        assert!(p.source.contains(&format!("o[{k}].x")));
    }
    assert_eq!(p.resources.constant_buffers.len(), 1);
    let d = translate_ds(&vs, &hs, &ds).unwrap();
    assert!(
        d.source
            .contains("[[patch(quad, 4)]] vertex StageOut tess_ds("),
        "{}",
        d.source
    );
    assert!(d.source.contains("float2 vmm_loc [[position_in_patch]]"));
    assert!(
        d.source
            .contains("vmm_cpout[(vmm_pid * 4u + 3u) * 1u + 0u]"),
        "{}",
        d.source
    );
}

#[test]
fn control_point_phase_and_clip_distances() {
    let (vs, hs, ds) = (f("clip_vs"), f("clip_hs"), f("clip_ds"));
    let i = tess_info(&vs, &hs, &ds).unwrap();
    assert_eq!((i.input_cps, i.output_cps, i.domain), (4, 4, 3));
    assert_eq!(i.partitioning, 2, "pow2");
    let h = translate_hs_kernel(&vs, &hs, &ds).unwrap();
    assert!(h.source.contains("static void vmm_cp("), "{}", h.source);
    assert!(
        h.source
            .contains("vmm_cp(o, vmm_pg, vmm_i, vmm_prim, vmm_cpin"),
        "{}",
        h.source
    );
    translate_vs_kernel(&vs, &hs, &ds, &cfg(3)).unwrap();
    translate_pc_kernel(&vs, &hs, &ds).unwrap();
    let d = translate_ds(&vs, &hs, &ds).unwrap();
    assert!(d.source.contains("[[clip_distance]]"), "{}", d.source);
    // the stages alone (CreateShader's check)
    assert_eq!(describe(&hs).unwrap().resources.constant_buffers.len(), 1);
    describe(&ds).unwrap();
    describe(&f("hs_quad_ccw")).unwrap();
}

#[test]
fn bytecode_counts_are_bounded() {
    let (vs, hs, ds) = (f("vs_default"), f("hs_quad_ccw"), f("ds_quad"));
    // the hull and domain shaders must agree on the patch
    assert!(tess_info(&vs, &hs, &f("clip_ds")).is_ok());
    assert!(
        tess_info(&vs, &ds, &ds).is_err(),
        "a domain shader as hull shader"
    );
    assert!(
        tess_info(&ds, &hs, &ds).is_err(),
        "a domain shader as vertex shader"
    );
    // dcl_input_control_point_count 33 (count in token bits 11..16)
    let bad = patched(&hs, 0x0100_2093, 0x0100_0093 | (33 << 11));
    assert!(tess_info(&vs, &bad, &ds).is_err());
    // a fork phase instance count past D3D's 32 (dcl_hs_fork_phase_instance_count 33
    // inserted would change lengths: the declared output control point count instead)
    let bad = patched(&hs, 0x0100_2094, 0x0100_0094 | (40 << 11));
    assert!(tess_info(&vs, &bad, &ds).is_err());
    // isolines (domain 1) are refused
    let iso = patched(&hs, 0x0100_1895, 0x0100_0895);
    let e = tess_info(&vs, &iso, &ds).unwrap_err().to_string();
    assert!(e.contains("isoline"), "{e}");
}
