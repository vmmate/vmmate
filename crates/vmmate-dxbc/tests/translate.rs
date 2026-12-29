//! Translator features on hand-assembled shaders: the emitted MSL text. (Compilation
//! and pixel checks of the same catalog live in crates/vmmate-metal/tests.)

mod shaders;

use vmmate_dxbc::msl::{TranslateError, Translated, translate};

fn tr(bytes: &[u8]) -> Translated {
    translate(bytes).unwrap_or_else(|e| panic!("translate: {e}"))
}

#[test]
fn every_catalog_shader_translates() {
    for (name, bytes) in shaders::all() {
        if let Err(e) = translate(&bytes) {
            panic!("{name}: {e}");
        }
    }
}

#[test]
fn rejected_shaders_fail_with_a_clear_error() {
    for (name, bytes, why) in shaders::rejected() {
        match translate(&bytes) {
            Err(TranslateError::Unsupported(msg) | TranslateError::Malformed(msg)) => {
                assert!(msg.contains(why), "{name}: {msg:?} lacks {why:?}")
            }
            other => panic!("{name}: expected Unsupported, got {other:?}"),
        }
    }
}

#[test]
fn a_trailing_ret_emits_exactly_one_return() {
    let t = tr(&shaders::ps_position());
    assert_eq!(
        t.source.matches("return finish(o, o_s);").count(),
        1,
        "{}",
        t.source
    );
    assert!(
        t.source.ends_with("    return finish(o, o_s);\n}\n"),
        "{}",
        t.source
    );
}

#[test]
fn input_less_shaders_have_no_stage_in_struct() {
    let t = tr(&shaders::fullscreen_vs());
    assert!(!t.source.contains("StageIn"), "{}", t.source);
    assert!(t.source.contains("[[vertex_id]]"));
    assert!(t.vertex_inputs.is_empty());
}

#[test]
fn pixel_position_w_undoes_metals_reciprocal() {
    let t = tr(&shaders::ps_position());
    assert!(
        t.source
            .contains("v[0].xyzw = float4(vmm_pos0.xyz, 1.0 / vmm_pos0.w).xyzw;"),
        "{}",
        t.source
    );
    assert!(t.source.contains("float4 vmm_pos0 [[position]]"));
    // only system values: no stage-in struct at all
    assert!(!t.source.contains("StageIn"));
}

#[test]
fn pixel_system_values_are_entry_parameters_in_their_lanes() {
    let t = tr(&shaders::ps_system_values());
    for want in [
        "bool vmm_ff1 [[front_facing]]",
        "uint vmm_sv1_y [[sample_id]]",
        "uint vmm_sv1_z [[primitive_id]]",
        "v[1].x = as_type<float>(vmm_ff1 ? 0xffffffffu : 0u);",
        "v[1].y = as_type<float>(vmm_sv1_y);",
        "v[1].z = as_type<float>(vmm_sv1_z);",
    ] {
        assert!(t.source.contains(want), "missing {want:?}:\n{}", t.source);
    }
}

#[test]
fn interpolation_modes_map_one_to_one() {
    let t = tr(&shaders::ps_interpolation_modes());
    for (reg, q) in [
        (1, " [[flat]]"),
        (2, ""), // linear: Metal's default (center_perspective)
        (3, " [[centroid_perspective]]"),
        (4, " [[center_no_perspective]]"),
        (5, " [[centroid_no_perspective]]"),
        (6, " [[sample_perspective]]"),
        (7, " [[sample_no_perspective]]"),
    ] {
        let i = reg - 1;
        let want = format!("    float4 in{reg}_texcoord{i} [[user(texcoord{i})]]{q};");
        assert!(
            t.source.lines().any(|l| l == want),
            "no {want:?}:\n{}",
            t.source
        );
    }
}

#[test]
fn pixel_scalar_outputs_are_identified_by_name() {
    let t = tr(&shaders::ps_depth_coverage_stencil());
    for want in [
        "float depth [[depth(any)]];",
        "uint mask [[sample_mask]];",
        "uint stencil [[stencil]];",
        "o_s.x = (as_type<float4>(uint4(0x3f000000u",
        "o_s.y = ",
        "o_s.z = ",
        "out.depth = o_s.x;",
    ] {
        assert!(t.source.contains(want), "missing {want:?}:\n{}", t.source);
    }
}

#[test]
fn output_less_pixel_shader_returns_void() {
    let t = tr(&shaders::ps_no_outputs());
    assert!(t.source.contains("fragment void ps_main("), "{}", t.source);
    assert!(!t.source.contains("StageOut"));
    assert!(t.source.contains("discard_fragment();"));
}

#[test]
fn clip_distances_and_layer_outputs() {
    let t = tr(&shaders::vs_clip_distance_layer());
    for want in [
        "float clip [[clip_distance]] [3];",
        "out.clip[0] = o[1].x;",
        "out.clip[1] = o[1].y;",
        "out.clip[2] = o[2].x;",
        "uint out1_sv_rendertargetarrayindex0 [[render_target_array_index]];",
        "out.out1_sv_rendertargetarrayindex0 = as_type<uint>(o[1].z);",
    ] {
        assert!(t.source.contains(want), "missing {want:?}:\n{}", t.source);
    }
}

/// The probe shader of opcode `name` (tests/shaders/probe.rs), translated.
fn probe(name: &str) -> Translated {
    let op = vmmate_dxbc::opcodes::OPCODES
        .iter()
        .find(|o| o.name == name)
        .unwrap();
    match shaders::probe::probe(op) {
        shaders::probe::Probe::Shader(b) => tr(&b),
        _ => panic!("{name} has no probe shader"),
    }
}

#[test]
fn comparison_sampled_textures_are_depth_textures() {
    for op in ["sample_c", "sample_c_lz"] {
        let t = probe(op);
        assert!(
            t.source.contains("depth2d<float> t0 [[texture(0)]]"),
            "{op}:\n{}",
            t.source
        );
        assert!(t.source.contains("t0.sample_compare(s0, "), "{}", t.source);
    }
}

#[test]
fn resources_report_slots_kinds_and_modes() {
    use vmmate_dxbc::msl::*;
    let t = tr(&shaders::tex::sample_c(false));
    assert_eq!(
        t.resources,
        ShaderResources {
            constant_buffers: vec![ConstantBufferBinding {
                register: 0,
                slot: 16,
                vec4s: 2
            }],
            textures: vec![TextureBinding {
                register: 0,
                slot: 0,
                kind: TextureKind::Texture2D,
                depth: true,
                component: ComponentType::Float,
            }],
            samplers: vec![SamplerBinding {
                register: 0,
                slot: 0,
                comparison: true
            }],
            uavs: vec![],
            uav_sizes_slot: None,
            loop_hits: false,
            uav_counters: 0,
            sample_pairs: vec![(0, 0)],
            srv_buffers: vec![],
        }
    );
    assert_eq!(
        (
            t.resources.cbuffer_mask(),
            t.resources.texture_mask(),
            t.resources.sampler_mask()
        ),
        (1, 1, 1)
    );
    let t = tr(&shaders::tex::ld_buffer());
    assert_eq!(t.resources.textures[0].kind, TextureKind::Buffer);
    assert_eq!(t.resources.textures[0].component, ComponentType::Uint);
    assert!(t.resources.samplers.is_empty());
}

/// Sample, gather and lod record which sampler reads which texture (the executor's A8 border
/// remap decides per pair): each pair once, sorted; a load names no sampler.
#[test]
fn resources_record_texture_sampler_pairs() {
    let t = tr(&shaders::tex::sample_pairs());
    assert_eq!(
        t.resources.sample_pairs,
        vec![(0, 0), (1, 0), (1, 1), (2, 1)]
    );
    for (name, bytes, want) in [
        ("gather4_po", shaders::tex::gather_po(), vec![(0, 0)]),
        ("gather4_c", shaders::tex::gather_c(), vec![(0, 0)]),
        (
            "sample_l",
            shaders::tex::sample_2d("sample_l"),
            vec![(0, 0)],
        ),
        ("ld", shaders::tex::ld_2d(), vec![]),
    ] {
        assert_eq!(tr(&bytes).resources.sample_pairs, want, "{name}");
    }
}

/// Every `[[attr(N)]]` number in the MSL (what the executor scanned before).
fn declared(src: &str, attr: &str) -> Vec<u32> {
    let pat = format!("[[{attr}(");
    let mut v: Vec<u32> = src
        .match_indices(&pat)
        .filter_map(|(i, _)| {
            let rest = &src[i + pat.len()..];
            rest[..rest.find(')')?].trim().parse().ok()
        })
        .collect();
    v.sort();
    v
}

#[test]
fn resources_match_the_msl_bindings_for_every_shader() {
    let mut all: Vec<(String, Vec<u8>)> = shaders::all();
    all.extend(
        vmmate_dxbc::tests_support::corpus()
            .into_iter()
            .map(|(p, b)| (p.display().to_string(), b)),
    );
    for (name, bytes) in all {
        let Ok(t) = translate(&bytes) else { continue };
        let r = &t.resources;
        use vmmate_dxbc::msl::TextureKind::{RawBuffer, StructuredBuffer};
        let buffer_uav = |k| matches!(k, RawBuffer | StructuredBuffer { .. });
        let mut bufs: Vec<u32> = r.constant_buffers.iter().map(|b| b.slot).collect();
        bufs.extend(r.uavs.iter().filter(|u| buffer_uav(u.kind)).map(|u| u.slot));
        bufs.extend(r.uav_sizes_slot);
        bufs.extend(
            (0..8)
                .filter(|n| r.uav_counters & (1 << n) != 0)
                .map(|n| vmmate_dxbc::msl::UAV_COUNTER_SLOT_BASE + n),
        );
        bufs.sort();
        // vertex buffers are stage_in attributes, not [[buffer]] parameters, so the
        // lists must match exactly
        assert_eq!(declared(&t.source, "buffer"), bufs, "{name}");
        let mut tex: Vec<u32> = r.textures.iter().map(|b| b.slot).collect();
        tex.extend(
            r.uavs
                .iter()
                .filter(|u| !buffer_uav(u.kind))
                .map(|u| u.slot),
        );
        tex.sort();
        assert_eq!(declared(&t.source, "texture"), tex, "{name}");
        let smp: Vec<u32> = r.samplers.iter().map(|b| b.slot).collect();
        assert_eq!(declared(&t.source, "sampler"), smp, "{name}");
    }
}

#[test]
fn compute_kernels_bounds_barriers_and_atomics() {
    let t = tr(&shaders::cs::tgsm_barrier());
    assert_eq!(t.entry, "cs_main");
    assert_eq!(t.threads_per_group, Some([64, 1, 1]));
    has(
        &t,
        &[
            "kernel void cs_main(",
            "uint vmm_lidx [[thread_index_in_threadgroup]]",
            "threadgroup uint g0[64];",
            "threadgroup_barrier(mem_flags::mem_threadgroup);",
            "if (vmm_a + 0u < vmm_n) g0[vmm_a + 0u] = vmm_v.x;",
        ],
    );
    has(
        &tr(&shaders::cs::raw_copy()),
        &[
            "texture_buffer<uint> t0 [[texture(0)]]",
            "device uint *u0 [[buffer(0)]]",
            "constant uint *vmm_uav_bytes [[buffer(30)]]",
            "uint vmm_n = (vmm_uav_bytes[0] / 4u);",
            "(vmm_a + 3u < vmm_n ? t0.read(vmm_a + 3u).x : 0u)",
        ],
    );
    has(
        &tr(&shaders::cs::structured_copy()),
        &[
            "uint vmm_a = vmm_si * 3u + vmm_so;",
            "vmm_si < vmm_n / 3u && vmm_so + 1u < 3u",
        ],
    );
    has(
        &tr(&shaders::cs::atomics()),
        &[
            "atomic_fetch_add_explicit((device atomic_uint *)&u0[vmm_a], as_type<uint>(vmm_v), memory_order_relaxed)",
            "atomic_fetch_min_explicit((device atomic_int *)&u0[vmm_a], as_type<int>(vmm_v)",
            "while (!atomic_compare_exchange_weak_explicit((device atomic_uint *)&u0[vmm_a], &vmm_e, vmm_v, memory_order_relaxed, memory_order_relaxed) && vmm_e == vmm_k) {}",
            "texture2d<uint, access::read_write> u2 [[texture(114)]]",
            "u2.atomic_fetch_add(vmm_c.xy, as_type<uint>(vmm_v))",
        ],
    );
    has(
        &tr(&shaders::cs::typed_uav()),
        &[
            "texture2d<float, access::read_write> u0 [[texture(112)]]",
            "u0.write(",
            " u0.fence(); }",
            "u0.read(vmm_c.xy)",
        ],
    );
}

#[test]
fn append_consume_counters_bind_in_the_slot_model() {
    use vmmate_dxbc::msl::{Options, translate_with};
    let next = Options {
        append_consume: true,
        ..Default::default()
    };
    // off (the default): refused as before
    match translate(&shaders::cs::append_consume()) {
        Err(TranslateError::Unsupported(m)) => assert!(
            m.starts_with(
                "imm_atomic_consume (append/consume counters need a hidden counter buffer"
            ),
            "{m}"
        ),
        other => panic!("{other:?}"),
    }
    let t = translate_with(&shaders::cs::append_consume(), next).unwrap();
    has(
        &t,
        &[
            "device atomic_uint *uc0 [[buffer(8)]]",
            "device atomic_uint *uc1 [[buffer(9)]]",
            "uint vmm_r = atomic_fetch_sub_explicit(uc0, 1u, memory_order_relaxed) - 1u;",
            "uint vmm_r = atomic_fetch_add_explicit(uc1, 1u, memory_order_relaxed);",
        ],
    );
    assert_eq!(t.resources.uav_counters, 0b11);
    assert_eq!(tr(&shaders::cs::raw_copy()).resources.uav_counters, 0);
    // u0-u7 only; a raw UAV at the counter's buffer slot collides; typed UAVs have none
    for (n, raw, typed, why) in [
        (8, None, false, "counters of u0-u7 only"),
        (1, Some(9), false, "share buffer(9)"),
        (2, None, true, "not a raw/structured UAV"),
    ] {
        match translate_with(&shaders::cs::counter_on(n, raw, typed), next) {
            Err(TranslateError::Unsupported(m) | TranslateError::Malformed(m)) => {
                assert!(m.contains(why), "u{n}: {m}")
            }
            other => panic!("u{n}: {other:?}"),
        }
    }
    // a typed UAV at buffer slot 9's register number is a texture: no collision
    assert!(translate_with(&shaders::cs::counter_on(1, None, false), next).is_ok());
}

#[test]
fn typed_uav_access_follows_use() {
    use vmmate_dxbc::msl::UavAccess;
    let t = tr(&shaders::cs::typed_uav_access());
    has(
        &t,
        &[
            "texture2d<float, access::write> u0 [[texture(112)]]",
            "texture2d<uint, access::read> u1 [[texture(113)]]",
            "u0.write(",
            "u1.read(vmm_c.xy)",
        ],
    );
    assert!(!t.source.contains("read_write"), "{}", t.source);
    assert!(!t.source.contains("fence()"), "{}", t.source);
    let access: Vec<_> = t
        .resources
        .uavs
        .iter()
        .map(|u| (u.register, u.access))
        .collect();
    assert_eq!(
        access,
        [
            (0, UavAccess::Write),
            (1, UavAccess::Read),
            (2, UavAccess::ReadWrite)
        ]
    );
    // atomics on a typed UAV need read_write
    has(
        &tr(&shaders::cs::atomics()),
        &["texture2d<uint, access::read_write> u2 [[texture(114)]]"],
    );
}

fn has(t: &Translated, wants: &[&str]) {
    for want in wants {
        assert!(t.source.contains(want), "missing {want:?}:\n{}", t.source);
    }
}

#[test]
fn loads_are_bounds_checked_and_offset() {
    has(
        &tr(&shaders::tex::ld_2d()),
        &[
            "uint4 vmm_i = as_type<uint4>(as_type<int4>(as_type<int4>(r[0].xyzw)) + int4(1, 0, 0, 0));",
            "uint vmm_l = min(vmm_i.w, t0.get_num_mip_levels() - 1u);",
            // out of range: 0, and the format's alpha default
            "float vmm_t0_adef = t0.sample(vmm_clamp0, float2(-1.0), level(0.0)).w;",
            "((vmm_i.w < t0.get_num_mip_levels() && vmm_i.x < t0.get_width(vmm_l) && vmm_i.y < t0.get_height(vmm_l)) ? t0.read(vmm_i.xy, vmm_l) : float4(0.0, 0.0, 0.0, vmm_t0_adef))",
        ],
    );
    has(
        &tr(&shaders::tex::ld_buffer()),
        &[
            "texture_buffer<uint> t0",
            "(vmm_i.x < t0.get_width()) ? t0.read(vmm_i.x) : uint4(0u)",
        ],
    );
}

#[test]
fn texture1d_is_declared_as_a_2d_texture() {
    has(
        &tr(&shaders::tex::sample_1d()),
        &[
            "texture2d<float> t0 [[texture(0)]]",
            "t0.sample(s0, float2(vmm_c.x, 0.5), level(",
        ],
    );
}

#[test]
fn sampling_variants_emit_their_metal_options() {
    has(
        &tr(&shaders::tex::sample_2d("sample_l")),
        &[", level((cb0[0].zzzz).x)"],
    );
    has(&tr(&shaders::tex::sample_2d("sample_b")), &[", bias("]);
    has(
        &tr(&shaders::tex::sample_2d("sample_d")),
        &[", gradient2d((r[1].xyzw).xy, (r[2].xyzw).xy)"],
    );
    has(
        &tr(&shaders::tex::sample_2d_array()),
        &["uint(clamp(rint(vmm_c.z), 0.0, float(t0.get_array_size() - 1u)))"],
    );
    has(
        &tr(&shaders::tex::gather("y")),
        &["t0.gather(s0, vmm_c.xy, int2(0), component::y)"],
    );
    has(
        &tr(&shaders::tex::gather_po()),
        &[
            "int2 vmm_o = (as_type<int4>(cb0[1].xyxx)).xy << 26 >> 26;",
            "vmm_c.xy += float2(vmm_o) / float2(t0.get_width(0), t0.get_height(0));",
        ],
    );
    has(
        &tr(&shaders::tex::gather_c()),
        &["depth2d<float> t0", "t0.gather_compare(s0, vmm_c.xy, "],
    );
    has(
        &tr(&shaders::tex::resinfo(1)),
        &[
            "float4(1.0 / float3(vmm_r.xyz), float(vmm_r.w))",
            "t0.get_array_size()",
        ],
    );
    has(
        &tr(&shaders::tex::lod()),
        &["t0.calculate_clamped_lod(s0, vmm_c.xy)"],
    );
}

/// The sample-mask variant ANDs the shader's own SV_Coverage with the mask, or adds a
/// `[[sample_mask]]` output when the shader has none.
#[test]
fn sample_mask_variant_masks_coverage() {
    let masked = vmmate_dxbc::msl::Options {
        sample_mask: Some(0x5),
        ..Default::default()
    };
    let own = vmmate_dxbc::msl::translate_with(&shaders::ps_depth_coverage_stencil(), masked)
        .unwrap()
        .source;
    assert!(
        own.contains("out.mask = as_type<uint>(o_s.y) & 0x5u;") && !own.contains("vmm_sample_mask"),
        "{own}"
    );
    let added = vmmate_dxbc::msl::translate_with(&shaders::ps_color(), masked)
        .unwrap()
        .source;
    for want in [
        "uint vmm_sample_mask [[sample_mask]];",
        "out.vmm_sample_mask = 0x5u;",
    ] {
        assert!(added.contains(want), "missing {want:?}:\n{added}");
    }
    let plain = tr(&shaders::ps_color());
    assert!(!plain.source.contains("sample_mask"), "{}", plain.source);
    let none = vmmate_dxbc::msl::translate_with(&shaders::ps_no_outputs(), masked)
        .unwrap()
        .source;
    assert!(none.contains("fragment StageOut ps_main("), "{none}");
}

/// A8-as-R8 render targets: the variant copies each selected SV_Target's alpha into red
/// after the output is assembled (alpha itself is kept for SRC_ALPHA blend factors); other
/// targets, dual-source's second source and the default translation are untouched.
#[test]
fn alpha_to_red_variant_writes_selected_targets_alpha_into_red() {
    use vmmate_dxbc::msl::{Options, translate_with};
    let plain = tr(&shaders::ps_two_targets()).source;
    assert!(!plain.contains(".x = out."), "{plain}");
    let rt1 = translate_with(
        &shaders::ps_two_targets(),
        Options {
            alpha_to_red: 0b10,
            ..Default::default()
        },
    )
    .unwrap()
    .source;
    assert!(
        rt1.contains("out.out1_sv_target1.x = out.out1_sv_target1.w;"),
        "{rt1}"
    );
    assert!(!rt1.contains("out.out0_sv_target0.x ="), "{rt1}");
    let assign = rt1
        .find("out.out1_sv_target1 = o[1];")
        .expect("target 1 assignment");
    let swap = rt1.find("out.out1_sv_target1.x =").unwrap();
    assert!(assign < swap, "{rt1}");
    let both = translate_with(
        &shaders::ps_two_targets(),
        Options {
            alpha_to_red: 0xff,
            ..Default::default()
        },
    )
    .unwrap()
    .source;
    assert!(
        both.contains("out.out0_sv_target0.x = out.out0_sv_target0.w;"),
        "{both}"
    );
    assert!(
        both.contains("out.out1_sv_target1.x = out.out1_sv_target1.w;"),
        "{both}"
    );
    let dual = translate_with(
        &shaders::ps_two_targets(),
        Options {
            alpha_to_red: 0b11,
            dual_source: true,
            ..Default::default()
        },
    )
    .unwrap()
    .source;
    assert!(
        dual.contains("out.out0_sv_target0.x = out.out0_sv_target0.w;"),
        "{dual}"
    );
    assert!(!dual.contains("out.out1_sv_target1.x ="), "{dual}");
    let none = translate_with(
        &shaders::ps_no_outputs(),
        Options {
            alpha_to_red: 1,
            ..Default::default()
        },
    )
    .unwrap()
    .source;
    assert!(!none.contains(".w;"), "{none}");
}

/// A pixel shader writing SV_Depth* drawn with no DSV bound: `drop_depth` omits the `[[depth(...)]]`
/// field and its store in `finish()` while keeping colour, coverage, stencil and discard side
/// effects, and `Translated::writes_depth` still reflects the shader.
#[test]
fn drop_depth_omits_depth_output_while_reporting_writes_depth() {
    use vmmate_dxbc::ShaderKind::Pixel;
    use vmmate_dxbc::asm::{Asm, Opnd, Sig, shader};
    use vmmate_dxbc::msl::{Options, translate_with};
    use vmmate_dxbc::opcodes::reg;

    let full = tr(&shaders::ps_depth_coverage_stencil());
    assert!(full.writes_depth);
    assert!(full.source.contains("float depth [[depth(any)]];"));
    assert!(full.source.contains("out.depth = o_s.x;"));

    let dropped = translate_with(
        &shaders::ps_depth_coverage_stencil(),
        Options {
            drop_depth: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        dropped.writes_depth,
        "writes_depth reflects the shader even with drop_depth"
    );
    assert!(!dropped.source.contains("[[depth("), "{}", dropped.source);
    assert!(
        !dropped.source.contains("out.depth ="),
        "{}",
        dropped.source
    );
    for keep in [
        "[[color(0)]]",
        "uint mask [[sample_mask]];",
        "uint stencil [[stencil]];",
    ] {
        assert!(
            dropped.source.contains(keep),
            "missing {keep:?}:\n{}",
            dropped.source
        );
    }

    // Depth-only pixel shader (with discard): dropping depth empties StageOut -> void return
    // while keeping the discard side effect.
    for (sem, reg_ty, kind) in [
        ("SV_Depth", reg::OUTPUT_DEPTH, "any"),
        (
            "SV_DepthGreaterEqual",
            reg::OUTPUT_DEPTH_GREATER_EQUAL,
            "greater",
        ),
        ("SV_DepthLessEqual", reg::OUTPUT_DEPTH_LESS_EQUAL, "less"),
    ] {
        let mut a = Asm::new(Pixel, 5, 0);
        a.ins("discard", &[Opnd::imm1(1)])
            .ins("mov", &[Opnd::scalar(reg_ty, &[]), Opnd::imm1(0x3f00_0000)])
            .ins("ret", &[]);
        let bytes = shader(
            &[Sig::f("SV_Position", 0, 1, 0, 0xf)],
            &[Sig::f(sem, 0, 0, 0xffff_ffff, 0x1)],
            &a,
        );
        let kept = tr(&bytes);
        assert!(kept.writes_depth, "{sem}");
        assert!(
            kept.source
                .contains(&format!("float depth [[depth({kind})]];")),
            "{sem}:\n{}",
            kept.source
        );
        let void_ps = translate_with(
            &bytes,
            Options {
                drop_depth: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(void_ps.writes_depth, "{sem}");
        assert!(
            !void_ps.source.contains("[[depth("),
            "{sem}:\n{}",
            void_ps.source
        );
        assert!(
            !void_ps.source.contains("StageOut"),
            "{sem}:\n{}",
            void_ps.source
        );
        assert!(
            void_ps.source.contains("fragment void ps_main("),
            "{sem}:\n{}",
            void_ps.source
        );
        assert!(
            void_ps.source.contains("discard_fragment();"),
            "{sem}:\n{}",
            void_ps.source
        );
    }

    // Ordinary colour-only PS: writes_depth is false and drop_depth is a no-op.
    let plain = tr(&shaders::ps_two_targets());
    assert!(!plain.writes_depth);
    let plain_dropped = translate_with(
        &shaders::ps_two_targets(),
        Options {
            drop_depth: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!plain_dropped.writes_depth);
    assert_eq!(plain.source, plain_dropped.source);
}

#[test]
fn vertex_and_instance_ids_subtract_metals_bases_and_points_are_one_pixel() {
    let points = vmmate_dxbc::msl::Options {
        point_size: true,
        ..Default::default()
    };
    let t = vmmate_dxbc::msl::translate_with(&shaders::vs_vertex_id_points(), points).unwrap();
    for want in [
        "uint vmm_vertex_id [[vertex_id]]",
        "uint vmm_base_vertex [[base_vertex]]",
        "uint vmm_instance_id [[instance_id]]",
        "uint vmm_base_instance [[base_instance]]",
        "v[2].x = as_type<float>(vmm_vertex_id - vmm_base_vertex);",
        "v[1].x = as_type<float>(vmm_instance_id - vmm_base_instance);",
        "float vmm_point_size [[point_size]];",
        "out.vmm_point_size = 1.0;",
    ] {
        assert!(t.source.contains(want), "missing {want:?}:\n{}", t.source);
    }
    // The default variant leaves point size alone (it costs every non-point draw).
    let plain = tr(&shaders::vs_vertex_id_points());
    assert!(!plain.source.contains("point_size"), "{}", plain.source);
}

#[test]
fn sparse_vertex_inputs_get_compact_attributes_and_full_metadata() {
    use vmmate_dxbc::msl::{ComponentType, VertexInput};
    let t = tr(&shaders::vs_sparse_inputs());
    let input =
        |semantic: &str, semantic_index, register, attribute, mask, component| VertexInput {
            semantic: semantic.into(),
            semantic_index,
            register,
            attribute,
            mask,
            used: mask,
            component,
        };
    assert_eq!(
        t.inputs,
        vec![
            input("POSITION", 0, 3, 0, 0x3, ComponentType::Float),
            input("COLOR", 0, 17, 1, 0xf, ComponentType::Float),
            input("TEXCOORD", 5, 29, 2, 0x1, ComponentType::Uint),
        ]
    );
    assert_eq!(
        t.vertex_inputs,
        vec![
            ("POSITION".into(), 0, 0, 3),
            ("COLOR".into(), 0, 1, 3),
            ("TEXCOORD".into(), 5, 2, 1),
        ]
    );
    for want in [
        "float4 in3_position0 [[attribute(0)]];",
        "float4 in17_color0 [[attribute(1)]];",
        "uint4 in29_texcoord5 [[attribute(2)]];",
        "v[3].xy = (in.in3_position0).xy;",
        "v[29].x = (as_type<float4>(in.in29_texcoord5)).x;",
    ] {
        assert!(t.source.contains(want), "missing {want:?}:\n{}", t.source);
    }
}

/// D3D11 SRV registers t0-t127 are legal; a typed UAV u# takes Metal texture(112 + #), so
/// only an SRV on that very slot is refused.
#[test]
fn high_srvs_are_legal_unless_they_collide_with_a_typed_uav() {
    let t = tr(&shaders::cs::high_srv_with_typed_uav(127));
    has(&t, &["[[texture(127)]]", "[[texture(112)]]"]);
    let t = tr(&shaders::cs::high_srv_with_typed_uav(111));
    has(&t, &["[[texture(111)]]"]);
    match translate(&shaders::cs::high_srv_with_typed_uav(112)) {
        Err(TranslateError::Unsupported(msg)) => {
            assert!(msg.contains("t112 and typed UAV u0"), "{msg}")
        }
        other => panic!("expected Unsupported, got {other:?}"),
    }
}

/// `Options::texture_records`: where `texture_records_apply` holds, the SRV textures leave
/// the entry's `[[texture(n)]]` parameters for one `VmmTexRec` member each, in register
/// order, read at buffer(TEXTURE_RECORD_SLOT) and copied to the same t# locals; elsewhere
/// the translation is unchanged.
#[test]
fn texture_records_replace_srv_texture_parameters() {
    use vmmate_dxbc::msl::*;
    let mut applied = 0;
    for (name, bytes) in shaders::all() {
        let plain = tr(&bytes);
        let rec = translate_with(
            &bytes,
            Options {
                texture_records: true,
                ..Default::default()
            },
        )
        .unwrap_or_else(|e| panic!("{name}: {e}"));
        if !texture_records_apply(plain.kind, &plain.resources) {
            assert_eq!(plain.source, rec.source, "{name}");
            continue;
        }
        applied += 1;
        let slot = format!("constant VmmTexRec &vmm_tr [[buffer({TEXTURE_RECORD_SLOT})]]");
        assert!(rec.source.contains(&slot), "{name}:\n{}", rec.source);
        let mut last = None;
        for b in &plain.resources.textures {
            let n = b.register;
            assert!(
                !rec.source.contains(&format!(" t{n} [[texture({n})]]")),
                "{name}: t{n} still a parameter:\n{}",
                rec.source
            );
            let local = format!(" t{n} = vmm_tr.t{n};");
            assert!(
                rec.source.contains(&local),
                "{name}: {local}\n{}",
                rec.source
            );
            // members in ascending register order
            let at = rec.source.find(&format!(" t{n};\n")).expect("member");
            assert!(last.is_none_or(|l| l < at), "{name}: member order");
            last = Some(at);
        }
        assert_eq!(rec.resources.textures.len(), plain.resources.textures.len());
    }
    assert!(applied > 0, "no catalog shader takes a texture record");
}

/// Every loop of every catalog shader spends the per-thread loop budget at its head,
/// and a function with such a loop declares the counter once (the default budget: the test
/// process leaves VMMATE_SHADER_LOOP_BUDGET unset).
#[test]
fn every_loop_spends_the_loop_budget() {
    use vmmate_dxbc::ShaderKind;
    use vmmate_dxbc::msl::{LOOP_BUDGET_DEFAULT, loop_budget, loop_budget_decl, loop_budget_head};
    if std::env::var_os("VMMATE_SHADER_LOOP_BUDGET").is_some() {
        return;
    }
    assert_eq!(loop_budget(), LOOP_BUDGET_DEFAULT);
    let mut looped = 0;
    // the catalog has no loop: a pixel shader and a compute kernel with one join it
    let ps_loop = shaders::ps(&[shaders::pos_in()], |a| {
        a.ins("loop", &[]).ins("break", &[]).ins("endloop", &[]);
    });
    let extra = [
        ("ps_loop".to_string(), ps_loop),
        ("cs_loop".to_string(), cs_loop(true)),
    ];
    for (name, bytes) in shaders::all().into_iter().chain(extra) {
        let t = tr(&bytes);
        // compute kernels report a spent budget, the other stages do not
        let report = t.kind == ShaderKind::Compute;
        let head = loop_budget_head(loop_budget(), report).unwrap();
        let decl = loop_budget_decl(loop_budget(), report.then_some("vmm_uav_bytes"));
        let src = t.source;
        let lines: Vec<&str> = src.lines().collect();
        let loops = lines
            .iter()
            .filter(|l| l.trim() == "while (true) {")
            .count();
        let heads = lines
            .windows(2)
            .filter(|w| w[0].trim() == "while (true) {" && w[1].trim() == head)
            .count();
        assert_eq!(heads, loops, "{name}: a loop without the budget head");
        let decls = lines.iter().filter(|l| l.trim() == decl).count();
        assert_eq!(decls, usize::from(loops > 0), "{name}: budget declarations");
        looped += usize::from(loops > 0);
    }
    assert_eq!(looped, 2, "the looping shaders");
    assert_eq!(loop_budget_head(0, false), None);
    assert_eq!(loop_budget_head(0, true), None);
}

/// A one-thread compute shader whose body is a loop that leaves at once, or empty.
fn cs_loop(looped: bool) -> Vec<u8> {
    use vmmate_dxbc::asm::*;
    let mut a = Asm::new(vmmate_dxbc::ShaderKind::Compute, 5, 0);
    shaders::temps(&mut a, 1);
    shaders::probe::dcl_thread_group(&mut a, 1, 1, 1);
    if looped {
        a.ins("loop", &[]).ins("break", &[]).ins("endloop", &[]);
    }
    a.ins("ret", &[]);
    shader(&[], &[], &a)
}

/// A compute kernel with a loop reports a spent budget. It declares the hit word's
/// type, reads its address from the UAV sizes table (declared and requested although the kernel
/// has no raw UAV) and adds to it at the exhausted branch only; a kernel without loops does none
/// of it.
#[test]
fn looping_compute_kernels_report_a_spent_budget() {
    use vmmate_dxbc::msl::{
        LOOP_HITS_TYPE, LOOP_HITS_WORD, UAV_SIZES_SLOT, loop_budget, loop_budget_decl,
        loop_budget_head,
    };
    let Some(head) = loop_budget_head(loop_budget(), true) else {
        return;
    };
    let t = tr(&cs_loop(true));
    assert!(t.resources.loop_hits);
    assert_eq!(t.resources.uav_sizes_slot, Some(UAV_SIZES_SLOT));
    assert!(t.resources.uavs.is_empty());
    let src = &t.source;
    assert_eq!(src.matches(LOOP_HITS_TYPE).count(), 1, "{src}");
    assert!(
        src.contains(&format!(
            "constant uint *vmm_uav_bytes [[buffer({UAV_SIZES_SLOT})]]"
        )),
        "{src}"
    );
    let decl = loop_budget_decl(loop_budget(), Some("vmm_uav_bytes"));
    assert!(
        decl.contains(&format!("(vmm_uav_bytes + {LOOP_HITS_WORD}u)")),
        "{decl}"
    );
    assert_eq!(src.matches(decl.as_str()).count(), 1, "{src}");
    assert_eq!(src.matches(head).count(), 1, "{src}");
    // the add sits in the exhausted branch, before its break, once per thread
    let (spent, spend) = head.split_once("break; }").unwrap();
    assert!(spent.starts_with("if (vmm_spin == 0u) {"), "{head}");
    assert!(spent.contains("if (!vmm_spin_hit) { vmm_spin_hit = true; atomic_fetch_add_explicit(vmm_lh.word, 1u, memory_order_relaxed); }"));
    assert_eq!(spend.trim(), "vmm_spin -= 1u;");
    let flat = tr(&cs_loop(false));
    assert!(!flat.resources.loop_hits);
    assert_eq!(flat.resources.uav_sizes_slot, None);
    for absent in ["VmmLoopHits", "vmm_lh", "vmm_uav_bytes", "vmm_spin"] {
        assert!(!flat.source.contains(absent), "{absent}: {}", flat.source);
    }
}

/// globallycoherent UAVs are declared device-coherent (MSL 3.2) and plain ones are
/// not; packed accesses (MslOpt::WIDE) keep the coherence; no other catalog shader changes.
#[test]
fn globallycoherent_uavs_are_device_coherent() {
    use vmmate_dxbc::msl::{MslOpt, Options, coherent, translate_with};
    if !coherent() {
        return;
    }
    let bytes = shaders::cs::coherent_uavs();
    let s = tr(&bytes).source;
    for want in [
        "coherent(device) device uint *u0 [[buffer(0)]]",
        "coherent(device) device uint *u2 [[buffer(2)]]",
        "device uint *u1 [[buffer(1)]]",
        "texture2d<uint, access::read_write, memory_coherence::memory_coherence_device> u3 [[texture(115)]]",
        "texture2d<uint, access::write> u4 [[texture(116)]]",
    ] {
        assert!(s.contains(want), "missing {want}:\n{s}");
    }
    assert!(!s.contains("coherent(device) device uint *u1"), "{s}");
    let wide = translate_with(
        &bytes,
        Options {
            msl: MslOpt(MslOpt::WIDE),
            ..Default::default()
        },
    )
    .unwrap()
    .source;
    assert!(
        wide.contains("*(coherent(device) device packed_uint4 *)(&u0[vmm_a])"),
        "{wide}"
    );
    assert!(!wide.contains("*(device packed_uint4 *)(&u0["), "{wide}");
    for (name, bytes) in shaders::all() {
        let src = tr(&bytes).source;
        let coherent = src.contains("coherent(device)") || src.contains("memory_coherence");
        assert_eq!(coherent, name == "cs_coherent_uavs", "{name}");
    }
}

/// A loop that holds a group sync spends the group-uniform
/// counter, so all threads of the group leave it at the same head; the loops without one, the
/// divergent loop before it and the one nested in it, keep the per-thread counter. Kernels
/// without such a loop never declare the group counter.
#[test]
fn loops_holding_a_group_sync_spend_the_group_budget() {
    use vmmate_dxbc::msl::{
        loop_budget, loop_budget_decl, loop_budget_group_decl, loop_budget_group_head,
        loop_budget_head,
    };
    let (Some(thread), Some(group)) = (
        loop_budget_head(loop_budget(), true),
        loop_budget_group_head(loop_budget(), true),
    ) else {
        return;
    };
    let src = tr(&shaders::cs::barrier_loops()).source;
    let lines: Vec<&str> = src.lines().map(str::trim).collect();
    let heads: Vec<&str> = lines
        .windows(2)
        .filter(|w| w[0] == "while (true) {")
        .map(|w| w[1])
        .collect();
    assert_eq!(heads, [thread, group, thread], "{src}");
    let decl = loop_budget_decl(loop_budget(), Some("vmm_uav_bytes"));
    assert_eq!(src.matches(decl.as_str()).count(), 1, "{src}");
    let gdecl = loop_budget_group_decl(loop_budget());
    assert_eq!(src.matches(gdecl.as_str()).count(), 1, "{src}");
    assert_eq!(src.matches("vmm_spin_g -= 1u;").count(), 1, "{src}");
    for (name, bytes) in shaders::all() {
        assert!(!tr(&bytes).source.contains("vmm_spin_g"), "{name}");
    }
}
