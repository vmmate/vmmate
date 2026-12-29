//! Block CG1's codegen optimisations (`Options::msl`, docs/designs/msl-codegen.md): the
//! emitted forms, the bindings they report, and that each one changes nothing else in the MSL.
//! The GPU results of the same shaders with the switches on are checked on the Mac
//! (crates/vmmate-metal/tests/compute_ops.rs).

mod shaders;

use shaders::probe::{dcl_raw, dcl_thread_group, dcl_uav_raw, dcl_uav_structured};
use vmmate_dxbc::asm::*;
use vmmate_dxbc::msl::{
    MslOpt, Options, SrvBufferBinding, Translated, UAV_SIZES_SLOT, translate_with,
};
use vmmate_dxbc::opcodes::reg;

fn with(bytes: &[u8], bits: u8) -> Translated {
    translate_with(
        bytes,
        Options {
            msl: MslOpt(bits),
            ..Default::default()
        },
    )
    .unwrap_or_else(|e| panic!("translate: {e}"))
}

/// The MSL with MslOpt::CB undone: struct blocks dropped, references back to pointers.
fn undo_cb(src: &str) -> String {
    let mut out = Vec::new();
    let mut lines = src.lines().peekable();
    while let Some(l) = lines.next() {
        if l.starts_with("struct VmmCb") {
            for l in lines.by_ref() {
                if l == "};" {
                    break;
                }
            }
            if lines.peek() == Some(&"") {
                lines.next();
            }
            continue;
        }
        out.push(l);
    }
    let mut s = out.join("\n") + "\n";
    for n in 0..14 {
        s = s
            .replace(
                &format!("constant VmmCb{n} &cb{n}"),
                &format!("constant float4 *cb{n}"),
            )
            .replace(&format!("cb{n}.v["), &format!("cb{n}["));
    }
    s
}

#[test]
fn switches_parse_master_and_overrides() {
    let vars = |pairs: &'static [(&'static str, &'static str)]| {
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    };
    assert_eq!(
        MslOpt::from_vars(vars(&[])),
        MslOpt::ALL,
        "on by default since the all-on build"
    );
    assert_eq!(
        MslOpt::from_vars(vars(&[("VMMATE_MSL_OPT", "1")])),
        MslOpt::ALL
    );
    assert_eq!(
        MslOpt::from_vars(vars(&[("VMMATE_MSL_OPT", "0")])),
        MslOpt(0)
    );
    assert_eq!(
        MslOpt::from_vars(vars(&[
            ("VMMATE_MSL_OPT", "1"),
            ("VMMATE_MSL_OPT_WIDE", "0")
        ])),
        MslOpt(MslOpt::CB | MslOpt::SRVBUF | MslOpt::SPECLOAD | MslOpt::HWLD)
    );
    assert_eq!(
        MslOpt::from_vars(vars(&[
            ("VMMATE_MSL_OPT", "0"),
            ("VMMATE_MSL_OPT_SRVBUF", " 1 ")
        ])),
        MslOpt(MslOpt::SRVBUF)
    );
    assert_eq!(
        MslOpt::from_vars(vars(&[
            ("VMMATE_MSL_OPT", "0"),
            ("VMMATE_MSL_OPT_CB", "yes")
        ])),
        MslOpt(0)
    );
    assert_eq!(
        MslOpt::from_vars(vars(&[("VMMATE_MSL_OPT_CB", "0")])),
        MslOpt(MslOpt::SRVBUF | MslOpt::WIDE | MslOpt::SPECLOAD | MslOpt::HWLD)
    );
}

#[test]
fn every_catalog_shader_translates_with_each_switch() {
    for (name, bytes) in shaders::all() {
        let off = with(&bytes, 0);
        for bits in [
            MslOpt::CB,
            MslOpt::SRVBUF,
            MslOpt::WIDE,
            MslOpt::SPECLOAD,
            MslOpt::ALL.0,
        ] {
            let on = translate_with(
                &bytes,
                Options {
                    msl: MslOpt(bits),
                    ..Default::default()
                },
            )
            .unwrap_or_else(|e| panic!("{name} ({bits}): {e}"));
            assert_eq!(on.entry, off.entry, "{name}");
            assert_eq!(
                on.resources.constant_buffers, off.resources.constant_buffers,
                "{name}"
            );
            assert_eq!(on.resources.uavs, off.resources.uavs, "{name}");
            assert_eq!(on.inputs, off.inputs, "{name}");
        }
        // CB changes nothing but the constant buffers' declarations and reads
        assert_eq!(
            undo_cb(&with(&bytes, MslOpt::CB).source),
            off.source,
            "{name}"
        );
    }
}

#[test]
fn sized_constant_buffers_become_struct_references() {
    let catalog = shaders::all();
    let with_cb: Vec<_> = catalog
        .iter()
        .filter(|(_, b)| !with(b, 0).resources.constant_buffers.is_empty())
        .collect();
    assert!(!with_cb.is_empty(), "the catalog has constant buffers");
    for (name, bytes) in with_cb {
        let t = with(bytes, MslOpt::CB);
        for b in &t.resources.constant_buffers {
            let n = b.register;
            assert!(
                t.source.contains(&format!(
                    "struct VmmCb{n} {{\n    float4 v[{}];\n}};",
                    b.vec4s.max(1)
                )) || b.vec4s == 4096,
                "{name}: cb{n} struct\n{}",
                t.source
            );
        }
        assert!(
            !t.source.contains("constant float4 *cb")
                || t.resources.constant_buffers.iter().any(|b| b.vec4s == 4096),
            "{name}"
        );
    }
}

#[test]
fn raw_srv_of_a_compute_shader_reads_a_device_buffer() {
    let off = with(&shaders::cs::raw_copy(), 0);
    let t = with(&shaders::cs::raw_copy(), MslOpt::SRVBUF);
    // u0 and u1 take buffers 0 and 1: t0 gets the next free slot
    assert_eq!(
        t.resources.srv_buffers,
        vec![SrvBufferBinding {
            register: 0,
            slot: 2
        }]
    );
    assert!(t.resources.textures.is_empty());
    assert_eq!(off.resources.textures.len(), 1);
    assert!(off.resources.srv_buffers.is_empty());
    assert_eq!(t.resources.uav_sizes_slot, Some(UAV_SIZES_SLOT));
    assert!(
        t.source.contains("device const uint *t0 [[buffer(2)]]"),
        "{}",
        t.source
    );
    assert!(t.source.contains("vmm_uav_bytes[2]"), "{}", t.source);
    assert!(!t.source.contains("texture_buffer"), "{}", t.source);
    // bufinfo of t0 reads the size table too
    assert!(!t.source.contains("t0.get_width()"), "{}", t.source);
}

#[test]
fn structured_srv_takes_the_lowest_free_slot() {
    let t = with(&shaders::cs::structured_copy(), MslOpt::SRVBUF);
    // u1 holds buffer 1: t1 goes to 0
    assert_eq!(
        t.resources.srv_buffers,
        vec![SrvBufferBinding {
            register: 1,
            slot: 0
        }]
    );
    assert!(
        t.source.contains("device const uint *t1 [[buffer(0)]]"),
        "{}",
        t.source
    );
}

/// A compute shader whose 16 raw UAVs take every buffer slot below the constant buffers.
fn full_slots() -> Vec<u8> {
    let mut a = Asm::new(vmmate_dxbc::ShaderKind::Compute, 5, 0);
    shaders::temps(&mut a, 2);
    dcl_thread_group(&mut a, 1, 1, 1);
    dcl_raw(&mut a, 0);
    for n in 0..16 {
        dcl_uav_raw(&mut a, n);
    }
    a.ins(
        "ld_raw",
        &[
            r(0, "xyzw"),
            Opnd::imm1(0),
            Opnd::src(reg::RESOURCE, &[0], "xyzw"),
        ],
    );
    for n in 0..16 {
        a.ins("store_raw", &[u(n, "xyzw"), Opnd::imm1(0), rs(0, "xyzw")]);
    }
    a.ins("ret", &[]);
    shader(&[], &[], &a)
}

#[test]
fn srv_without_a_free_slot_stays_a_texture_buffer() {
    let t = with(&full_slots(), MslOpt::SRVBUF);
    assert!(t.resources.srv_buffers.is_empty());
    assert_eq!(t.resources.textures.len(), 1);
    assert!(t.source.contains("texture_buffer<uint> t0"), "{}", t.source);
}

#[test]
fn vertex_shaders_keep_texture_buffers() {
    // the vertex stage's buffers 0-15 are vertex buffers
    for (name, bytes) in shaders::all() {
        let t = with(&bytes, MslOpt::SRVBUF);
        if t.entry == "vs_main" {
            assert!(t.resources.srv_buffers.is_empty(), "{name}");
        }
    }
}

#[test]
fn wide_accesses_keep_the_word_path_as_fallback() {
    let t = with(&shaders::cs::raw_copy(), MslOpt::WIDE | MslOpt::SRVBUF);
    let s = &t.source;
    // the 4-word load of t0 and store to u0: one packed access each, guarded by the last word
    assert!(
        s.contains("(vmm_a + 3u < vmm_n ? uint4(*(device const packed_uint4 *)(&t0[vmm_a]))"),
        "{s}"
    );
    assert!(
        s.contains("if (vmm_a + 3u < vmm_n) *(device packed_uint4 *)(&u0[vmm_a]) = vmm_v.xyzw;"),
        "{s}"
    );
    // ... and the per-word code stays for a range cut by the end of the buffer
    assert!(
        s.contains("if (vmm_a + 3u < vmm_n) u0[vmm_a + 3u] = vmm_v.w;"),
        "{s}"
    );
    assert!(
        s.contains("(vmm_a + 3u < vmm_n ? t0[vmm_a + 3u] : 0u)"),
        "{s}"
    );
    // texture-buffer SRVs (SRVBUF off) are never cast
    let tb = with(&shaders::cs::raw_copy(), MslOpt::WIDE);
    assert!(!tb.source.contains("packed_uint4 *)(&t0"), "{}", tb.source);
    assert!(tb.source.contains("packed_uint4 *)(&u0"), "{}", tb.source);
}

#[test]
fn wide_loads_read_only_the_words_the_destination_takes() {
    // ld_structured r0.xy, t1.xyxx: two words
    let t = with(
        &shaders::cs::structured_copy(),
        MslOpt::WIDE | MslOpt::SRVBUF,
    );
    assert!(
        t.source
            .contains("uint4(uint2(*(device const packed_uint2 *)(&t1[vmm_a])), 0u, 0u)"),
        "{}",
        t.source
    );
    assert!(
        t.source
            .contains("*(device packed_uint2 *)(&u1[vmm_a]) = vmm_v.xy;"),
        "{}",
        t.source
    );
    // single words (the TGSM kernel) are left alone
    let g = with(&shaders::cs::tgsm_barrier(), MslOpt::WIDE);
    assert!(!g.source.contains("packed_uint"), "{}", g.source);
    assert_eq!(g.source, with(&shaders::cs::tgsm_barrier(), 0).source);
}

/// DXBC_NEXT (`Options::append_consume`, default on in the executor) with each switch: the
/// hidden counters keep their slots and code, and SRVBUF skips their buffer slots. u0 and u1
/// are structured with counters (buffers 8 and 9), u2-u7 raw (buffers 2-7): t0 lands on 10.
fn counters_and_srv() -> Vec<u8> {
    let mut a = Asm::new(vmmate_dxbc::ShaderKind::Compute, 5, 0);
    shaders::temps(&mut a, 3);
    dcl_thread_group(&mut a, 64, 1, 1);
    dcl_raw(&mut a, 0);
    dcl_uav_structured(&mut a, 0, 4);
    dcl_uav_structured(&mut a, 1, 4);
    for n in 2..8 {
        dcl_uav_raw(&mut a, n);
    }
    a.ins("imm_atomic_consume", &[r(0, "x"), u(0, "x")])
        .ins(
            "ld_structured",
            &[
                r(1, "x"),
                rs(0, "xxxx"),
                Opnd::imm1(0),
                Opnd::src(reg::UNORDERED_ACCESS_VIEW, &[0], "xxxx"),
            ],
        )
        .ins(
            "ld_raw",
            &[
                r(2, "x"),
                Opnd::imm1(0),
                Opnd::src(reg::RESOURCE, &[0], "xxxx"),
            ],
        )
        .ins("iadd", &[r(1, "x"), rs(1, "xxxx"), rs(2, "xxxx")])
        .ins("imm_atomic_alloc", &[r(0, "y"), u(1, "x")])
        .ins(
            "store_structured",
            &[u(1, "x"), rs(0, "yyyy"), Opnd::imm1(0), rs(1, "xxxx")],
        );
    for n in 2..8 {
        a.ins("store_raw", &[u(n, "x"), Opnd::imm1(0), rs(1, "xxxx")]);
    }
    a.ins("ret", &[]);
    shader(&[], &[], &a)
}

#[test]
fn append_consume_counters_keep_their_slots_under_each_switch() {
    let next = |bits: u8| {
        translate_with(
            &counters_and_srv(),
            Options {
                append_consume: true,
                msl: MslOpt(bits),
                ..Default::default()
            },
        )
        .unwrap_or_else(|e| panic!("{bits}: {e}"))
    };
    assert_eq!(next(0).resources.uav_counters, 0b11);
    for bits in [MslOpt::CB, MslOpt::SRVBUF, MslOpt::WIDE, MslOpt::ALL.0] {
        let t = next(bits);
        assert_eq!(t.resources.uav_counters, 0b11, "{bits}");
        for line in [
            "device atomic_uint *uc0 [[buffer(8)]]",
            "device atomic_uint *uc1 [[buffer(9)]]",
            "atomic_fetch_sub_explicit(uc0, 1u, memory_order_relaxed) - 1u",
            "atomic_fetch_add_explicit(uc1, 1u, memory_order_relaxed)",
        ] {
            assert!(t.source.contains(line), "{bits}: {line}\n{}", t.source);
        }
        if bits & MslOpt::SRVBUF == 0 {
            assert!(t.resources.srv_buffers.is_empty(), "{bits}");
            continue;
        }
        assert_eq!(
            t.resources.srv_buffers,
            vec![SrvBufferBinding {
                register: 0,
                slot: 10
            }],
            "{bits}"
        );
        assert!(
            t.source.contains("device const uint *t0 [[buffer(10)]]"),
            "{bits}\n{}",
            t.source
        );
    }
}

#[test]
fn every_catalog_shader_translates_with_dxbc_next_and_each_switch() {
    let opts = |bits: u8| Options {
        append_consume: true,
        msl: MslOpt(bits),
        ..Default::default()
    };
    for (name, bytes) in shaders::all() {
        let Ok(off) = translate_with(&bytes, opts(0)) else {
            continue;
        };
        for bits in [
            MslOpt::CB,
            MslOpt::SRVBUF,
            MslOpt::WIDE,
            MslOpt::SPECLOAD,
            MslOpt::ALL.0,
        ] {
            let on = translate_with(&bytes, opts(bits))
                .unwrap_or_else(|e| panic!("{name} ({bits}): {e}"));
            assert_eq!(on.entry, off.entry, "{name}");
            assert_eq!(
                on.resources.uav_counters, off.resources.uav_counters,
                "{name}"
            );
            assert_eq!(on.resources.uavs, off.resources.uavs, "{name}");
        }
    }
}

#[test]
fn specload_follows_the_master_and_its_own_switch() {
    let vars = |pairs: &'static [(&'static str, &'static str)]| {
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    };
    assert!(MslOpt::from_vars(vars(&[])).has(MslOpt::SPECLOAD));
    assert!(MslOpt::ALL.has(MslOpt::SPECLOAD));
    assert!(!MslOpt::from_vars(vars(&[("VMMATE_MSL_OPT_SPECLOAD", "0")])).has(MslOpt::SPECLOAD));
    assert!(!MslOpt::from_vars(vars(&[("VMMATE_MSL_OPT", "0")])).has(MslOpt::SPECLOAD));
    assert_eq!(
        MslOpt::from_vars(vars(&[
            ("VMMATE_MSL_OPT", "0"),
            ("VMMATE_MSL_OPT_SPECLOAD", "1")
        ])),
        MslOpt(MslOpt::SPECLOAD)
    );
    assert!(
        !MslOpt::from_vars(vars(&[
            ("VMMATE_MSL_OPT", "0"),
            ("VMMATE_MSL_OPT_SPECLOAD", "yes")
        ]))
        .has(MslOpt::SPECLOAD)
    );
}

/// SPECLOAD: no size query at a load's mip level is left, each size is read once at the top of
/// the body, the fetch is clamped and selected, and shaders without loads are unchanged.
#[test]
fn specload_ld_reads_each_texture_size_once() {
    let mut changed = 0;
    for (name, bytes) in shaders::all() {
        let off = with(&bytes, 0);
        let on = with(&bytes, MslOpt::SPECLOAD);
        assert_eq!(on.entry, off.entry, "{name}");
        assert_eq!(on.resources.textures, off.resources.textures, "{name}");
        if on.source == off.source || !off.source.contains("(vmm_l)") {
            continue;
        }
        changed += 1;
        assert!(!on.source.contains("(vmm_l)"), "{name}\n{}", on.source);
        let decls: Vec<&str> = on
            .source
            .lines()
            .filter(|l| l.trim_start().starts_with("uint vmm_t"))
            .collect();
        assert!(!decls.is_empty(), "{name}\n{}", on.source);
        for d in &decls {
            assert_eq!(
                on.source.matches(d.trim()).count(),
                1,
                "{name}: {d}\n{}",
                on.source
            );
        }
    }
    assert!(changed >= 4, "the catalog's ld shaders changed: {changed}");
    let t = with(&shaders::tex::ld_2d(), MslOpt::SPECLOAD);
    for want in [
        "uint vmm_t0_num_mip_levels = t0.get_num_mip_levels();",
        "uint vmm_t0_width = t0.get_width();",
        "uint vmm_t0_height = t0.get_height();",
        "uint vmm_l = min(vmm_i.w, vmm_t0_num_mip_levels - 1u);",
        "vmm_i.x < max(vmm_t0_width >> vmm_l, 1u)",
        "vmm_i.y < max(vmm_t0_height >> vmm_l, 1u)",
        "t0.read(uint2(min(vmm_i.x, max(vmm_t0_width >> vmm_l, 1u) - 1u), min(vmm_i.y, max(vmm_t0_height >> vmm_l, 1u) - 1u)), vmm_l)",
        "float vmm_t0_adef = t0.sample(vmm_clamp0, float2(-1.0), level(0.0)).w;",
        "select(float4(0.0, 0.0, 0.0, vmm_t0_adef), t0.read(",
    ] {
        assert!(t.source.contains(want), "{want}\n{}", t.source);
    }
    let b = with(&shaders::tex::ld_buffer(), MslOpt::SPECLOAD);
    assert!(b.source.contains("vmm_i.x < vmm_t0_width"), "{}", b.source);
    assert!(
        b.source
            .contains("t0.read(min(vmm_i.x, max(vmm_t0_width, 1u) - 1u))"),
        "{}",
        b.source
    );
    assert!(!b.source.contains(" ? t0.read"), "{}", b.source);
}

#[test]
fn hwld_follows_the_master_and_its_own_switch() {
    let vars = |pairs: &'static [(&'static str, &'static str)]| {
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    };
    assert!(MslOpt::from_vars(vars(&[])).has(MslOpt::HWLD));
    assert!(MslOpt::ALL.has(MslOpt::HWLD));
    assert!(!MslOpt::from_vars(vars(&[("VMMATE_MSL_OPT_HWLD", "0")])).has(MslOpt::HWLD));
    assert!(!MslOpt::from_vars(vars(&[("VMMATE_MSL_OPT", "0")])).has(MslOpt::HWLD));
    assert_eq!(
        MslOpt::from_vars(vars(&[
            ("VMMATE_MSL_OPT", "0"),
            ("VMMATE_MSL_OPT_HWLD", "1")
        ])),
        MslOpt(MslOpt::HWLD)
    );
}

/// HWLD: ld reads at its raw coordinates with no size query, compare or select, on its own
/// and over SPECLOAD; the guarded forms give a float texture's alpha default out of range (B1).
#[test]
fn hwld_ld_reads_unguarded() {
    for bits in [MslOpt::HWLD, MslOpt::HWLD | MslOpt::SPECLOAD] {
        let t = with(&shaders::tex::ld_2d(), bits);
        assert!(
            t.hwld && t.source.contains("t0.read(vmm_i.xy, vmm_i.w)"),
            "{}",
            t.source
        );
        for gone in [
            "get_width",
            "get_num_mip_levels",
            "select(",
            " ? t0.read",
            "vmm_clamp0",
        ] {
            assert!(!t.source.contains(gone), "{gone}\n{}", t.source);
        }
        let b = with(&shaders::tex::ld_buffer(), bits);
        assert!(b.source.contains("t0.read(vmm_i.x)"), "{}", b.source);
        assert!(!b.source.contains("get_width"), "{}", b.source);
        let a = with(&shaders::tex::ld_2d_array(), bits);
        assert!(!a.source.contains("get_array_size"), "{}", a.source);
    }
    let guarded = with(&shaders::tex::ld_2d(), 0);
    assert!(!guarded.hwld);
    assert!(
        guarded
            .source
            .contains(": float4(0.0, 0.0, 0.0, vmm_t0_adef))"),
        "{}",
        guarded.source
    );
    assert!(
        guarded
            .source
            .contains("constexpr sampler vmm_clamp0(address::clamp_to_zero, filter::nearest);"),
        "{}",
        guarded.source
    );
    let buf = with(&shaders::tex::ld_buffer(), 0);
    assert!(buf.source.contains(": uint4(0u))"), "{}", buf.source);
    assert!(!buf.source.contains("vmm_clamp0"), "{}", buf.source);
}

/// HWLD: ftou / ftoi of a register use the hardware conversion; an immediate keeps the
/// explicit form (the compiler folds an out-of-range constant conversion to poison).
#[test]
fn hwld_converts_registers_natively_and_keeps_immediates_explicit() {
    for op in ["ftou", "ftoi"] {
        let reg = shaders::alu::ps(|p| {
            p.ins(op, &[r(0, "xy"), cb(0, 0, "xyxx")]);
        });
        let imm = shaders::alu::ps(|p| {
            p.ins(op, &[r(0, "xy"), Opnd::immf([5e9, -1.0, 0.0, 0.0])]);
        });
        let off = with(&reg, 0);
        assert!(off.source.contains("> 0x7f800000u"), "{op}\n{}", off.source);
        let on = with(&reg, MslOpt::HWLD);
        assert!(!on.source.contains("> 0x7f800000u"), "{op}\n{}", on.source);
        for clamp in ["4294967040.0", "2147483520.0"] {
            assert!(!on.source.contains(clamp), "{op}\n{}", on.source);
        }
        assert!(
            with(&imm, MslOpt::HWLD).source.contains("> 0x7f800000u"),
            "{op}"
        );
    }
}
