//! G19 coverage classes (msl/cov.rs): compute derivatives, quad votes, raw gathers, SV_ViewID,
//! per-vertex attributes and the barycentric position fix, over DXC-compiled fixtures
//! (tests/probes: DXC 1.9.2609; tests/cov: the native DXC 1.9 build, tests/cov/NOTICE). Each class
//! translates under `Coverage::BASE` (per-vertex under its own bit), keeps its old refusal
//! under `Coverage::NONE`, and the emitted MSL compiles offline (`xcrun metal`, no GPU).

#[path = "../../vmmate-dxbc/tests/metalc.rs"]
mod metalc;

use std::path::PathBuf;
use std::process::Command;

use vmmate_dxil::{Coverage, Options, Translated, translate};

fn fixture(name: &str) -> Vec<u8> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests");
    let p = ["probes", "cov"]
        .iter()
        .map(|d| root.join(d).join(format!("{name}.cso")))
        .find(|p| p.exists())
        .unwrap_or_else(|| panic!("fixture {name}"));
    std::fs::read(p).unwrap()
}

fn with(c: Coverage) -> Options {
    Options {
        coverage: c,
        ..Default::default()
    }
}

fn ok(name: &str, c: Coverage) -> Translated {
    translate(&fixture(name), &with(c)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn refused(name: &str, c: Coverage) -> String {
    match translate(&fixture(name), &with(c)) {
        Ok(_) => panic!("{name}: translated"),
        Err(e) => {
            assert!(
                matches!(e, vmmate_dxil::Error::Unsupported(_)),
                "{name}: {e}"
            );
            e.to_string()
        }
    }
}

fn has(t: &Translated, needles: &[&str]) {
    for n in needles {
        assert!(t.source.contains(n), "missing {n:?} in:\n{}", t.source);
    }
}

fn lacks(t: &Translated, needles: &[&str]) {
    for n in needles {
        assert!(!t.source.contains(n), "unexpected {n:?} in:\n{}", t.source);
    }
}

fn compile(tag: &str, t: &[(&str, &Translated)]) {
    let srcs: Vec<(String, String)> = t
        .iter()
        .map(|(n, t)| ((*n).to_string(), t.source.clone()))
        .collect();
    if let Some(errors) = metalc::compile(tag, &srcs) {
        assert!(errors.is_empty(), "xcrun metal: {errors:#?}");
    }
}

/// `xcrun metal -std=metal4.0 -c` (vertex_value is MSL 4.0); skipped like metalc without it.
fn compile_metal4(tag: &str, src: &str) {
    if !metalc::available() {
        eprintln!("{tag}: offline Metal compilation skipped (no xcrun metal)");
        return;
    }
    let base = std::env::var_os("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("metal4-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("s.metal");
    std::fs::write(&f, src).unwrap();
    let out = Command::new("xcrun")
        .args(["metal", "-std=metal4.0", "-c"])
        .arg(&f)
        .arg("-o")
        .arg(dir.join("s.air"))
        .output()
        .expect("xcrun metal");
    assert!(
        out.status.success(),
        "{tag}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn compute_derivatives_2d_quads_remap_thread_ids() {
    let t = ok("cov_deriv2d_cs", Coverage::BASE);
    has(
        &t,
        &[
            "uint vmm_hlt [[thread_index_in_threadgroup]]",
            // 8x4 group: 4 quads per row, 8 per slice
            "uint vmm_s = vmm_q % 8u;",
            "(vmm_s % 4u) * 2u + (vmm_j & 1u)",
            "uint vmm_lt = vmm_gtid.x + vmm_gtid.y * 8u + vmm_gtid.z * 32u;",
            "uint3 vmm_dtid = vmm_gid * uint3(8u, 4u, 1u) + vmm_gtid;",
            "ushort vmm_qj [[thread_index_in_quadgroup]]",
            "ushort(vmm_qj | 1)",
            "ushort(vmm_qj | 2)",
            "gradient2d(",
            "exp2(clamp(",
            "sample_compare(",
            "log2(max(length(float2(",
        ],
    );
    lacks(
        &t,
        &[
            "[[thread_position_in_threadgroup]]",
            "[[thread_position_in_grid]]",
            "calculate_unclamped_lod",
            "bias(",
        ],
    );
    assert_eq!(t.threads_per_group, [8, 4, 1]);
    let e = refused("cov_deriv2d_cs", Coverage::NONE);
    assert!(e.contains("outside pixel shaders"), "{e}");
    compile("cov-deriv2d", &[("cov_deriv2d_cs", &t)]);
}

#[test]
fn compute_derivatives_1d_quads_keep_metal_lane_order() {
    let t = ok("cov_deriv1d_cs", Coverage::BASE);
    has(
        &t,
        &[
            "quad_shuffle(",
            "gradient2d(",
            "[[thread_position_in_grid]]",
        ],
    );
    lacks(&t, &["vmm_hlt", "vmm_qj"]);
    let p = ok("sm66_derivatives_cs", Coverage::BASE);
    has(&p, &["vmm_hlt", "gradient2d("]);
    let c = ok("cov_cube_cs", Coverage::BASE);
    has(&c, &["gradientcube(", "gradient3d("]);
    compile(
        "cov-deriv1d",
        &[
            ("cov_deriv1d_cs", &t),
            ("sm66_derivatives_cs", &p),
            ("cov_cube_cs", &c),
        ],
    );
}

#[test]
fn clamped_lod_in_compute_stays_refused() {
    let e = refused("cov_lodclamped_cs", Coverage::BASE);
    assert!(
        e.contains("CalculateLevelOfDetail (clamped) in compute shaders"),
        "{e}"
    );
}

#[test]
fn compare_sampling_in_compute_takes_gradients_and_clamps() {
    let t = ok("cov_cmpcube_cs", Coverage::BASE);
    has(
        &t,
        &[
            "sample_compare(",
            "gradientcube(",
            "gradient2d(",
            "min_lod_clamp(",
        ],
    );
    compile("cov-cmpcube", &[("cov_cmpcube_cs", &t)]);
}

#[test]
fn unclamped_lod_is_anisotropic_with_a_static_anisotropic_sampler() {
    let bytes = fixture("cov_lodaniso_cs");
    let c = vmmate_dxil::container::Container::parse(&bytes).unwrap();
    let layout = vmmate_dxil::rootsig::parse_rts0(c.root_signature().unwrap()).unwrap();
    let opts = Options {
        binding: vmmate_dxil::msl::Binding::Root(layout),
        coverage: Coverage::BASE,
        ..Default::default()
    };
    let t = translate(&bytes, &opts).unwrap();
    has(
        &t,
        &[
            "vmm_lod_aniso(",
            ", 8.0f)",
            "static inline float vmm_lod_aniso(",
        ],
    );
    // the slot model binds its samplers at run time: the isotropic LOD (a documented gap)
    let s = ok("cov_lodaniso_cs", Coverage::BASE);
    has(&s, &["log2(max(length(float2("]);
    lacks(&s, &["vmm_lod_aniso"]);
    compile("cov-lodaniso", &[("root", &t), ("slots", &s)]);
}

#[test]
fn mesh_and_amplification_quads_follow_the_2d_layout() {
    let m = ok("cov_mesh2d_ms", Coverage::BASE);
    has(
        &m,
        &[
            "uint vmm_hlt [[thread_index_in_threadgroup]]",
            "uint vmm_lt = vmm_gtid.x + vmm_gtid.y * 4u",
            "quad_shuffle(",
            "quad_shuffle_xor(",
        ],
    );
    lacks(&m, &["uint vmm_lt [[thread_index_in_threadgroup]]"]);
    let a = ok("cov_amp2d_as", Coverage::BASE);
    has(
        &a,
        &[
            "uint vmm_hlt [[thread_index_in_threadgroup]]",
            "quad_shuffle_xor(",
        ],
    );
    lacks(&a, &["uint vmm_lt [[thread_index_in_threadgroup]]"]);
    // 1D mesh quads (numthreads 4x1x1): no remap
    let d = ok("sm66_mesh_derivatives_ms", Coverage::BASE);
    has(&d, &["quad_shuffle(", "gradient2d("]);
    lacks(&d, &["vmm_hlt"]);
    let e = refused("sm66_mesh_derivatives_ms", Coverage::NONE);
    assert!(e.contains("outside pixel shaders"), "{e}");
    let e = refused("cov_mesh2d_ms", Coverage::NONE);
    assert!(e.contains("derivatives"), "{e}");
    compile(
        "cov-mesh",
        &[
            ("cov_mesh2d_ms", &m),
            ("cov_amp2d_as", &a),
            ("sm66_mesh_derivatives_ms", &d),
        ],
    );
}

#[test]
fn quad_votes() {
    let t = ok("sm67_quadany_ps", Coverage::BASE);
    has(&t, &["quad_any(bool(", "quad_all(bool("]);
    lacks(&t, &["vmm_qv"]);
    let e = refused("sm67_quadany_ps", Coverage::NONE);
    assert!(e.contains("QuadVote"), "{e}");
    // SM 6.6+ quad reads in a 2D group follow D3D's 2D quads: remapped without derivatives
    let q = ok("cov_quad66_cs", Coverage::BASE);
    has(&q, &["vmm_hlt", "quad_shuffle_xor(", "quad_any(bool("]);
    let q0 = ok(
        "cov_quad66_cs",
        Coverage {
            compute_derivatives: false,
            ..Coverage::BASE
        },
    );
    lacks(&q0, &["vmm_hlt"]);
    compile(
        "cov-quad",
        &[("sm67_quadany_ps", &t), ("cov_quad66_cs", &q), ("q0", &q0)],
    );
}

#[test]
fn raw_gathers_on_16_and_32_bit_views() {
    let t = ok("sm67_texops_ps", Coverage::BASE);
    has(&t, &["texture2d<uint", ".gather(", "component::x"]);
    let h = ok("cov_gatherraw16_ps", Coverage::BASE);
    has(&h, &[".gather(", "component::x"]);
    let e = refused("sm67_texops_ps", Coverage::NONE);
    assert!(e.contains("TextureGatherRaw"), "{e}");
    let e = refused("cov_gatherraw64_ps", Coverage::BASE);
    assert!(e.contains("64-bit"), "{e}");
    compile(
        "cov-gatherraw",
        &[("sm67_texops_ps", &t), ("cov_gatherraw16_ps", &h)],
    );
}

#[test]
fn view_id_is_zero_without_view_instancing() {
    let t = ok("sm61_viewid_vs", Coverage::BASE);
    has(&t, &[" = 0u;"]);
    let e = refused("sm61_viewid_vs", Coverage::NONE);
    assert!(e.contains("SV_ViewID"), "{e}");
    compile("cov-viewid", &[("sm61_viewid_vs", &t)]);
}

#[test]
fn barycentrics_declare_position_and_interpolation() {
    let t = ok("cov_bary_ps", Coverage::NONE);
    has(
        &t,
        &[
            "float3 vmm_bary [[barycentric_coord, center_no_perspective]]",
            "float4 vmm_bpos [[position]]",
        ],
    );
    compile("cov-bary", &[("cov_bary_ps", &t)]);
}

#[test]
fn attribute_at_vertex_through_vertex_value() {
    let pv = Coverage {
        per_vertex: true,
        ..Coverage::BASE
    };
    let e = refused("sm61_barycentrics_ps", Coverage::BASE);
    assert!(e.contains("GetAttributeAtVertex"), "{e}");
    let t = ok("sm61_barycentrics_ps", pv);
    has(
        &t,
        &[
            "vertex_value<float4> ",
            ".get(vertex_index::first)",
            ".get(vertex_index::second)",
            ".get(vertex_index::third)",
            "[[barycentric_coord, center_perspective]]",
        ],
    );
    lacks(&t, &["[[flat]]"]);
    compile_metal4("sm61_barycentrics_ps", &t.source);
    let i = ok("cov_attrint_ps", pv);
    has(
        &i,
        &[
            "vertex_value<uint4> ",
            ".get(vertex_index::third)",
            ".get(vertex_index::first)",
        ],
    );
    compile_metal4("cov_attrint_ps", &i.source);
}
