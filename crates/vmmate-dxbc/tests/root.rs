//! The D3D12 root binding model of the DXBC translator (`translate_root`): the hand-assembled
//! catalog translates in root mode wherever the slot model does, under two root layouts (every
//! resource in descriptor tables; root constants, root descriptors and static samplers), uses
//! only the shared fixed indices, and compiles with Apple's offline compiler.

mod metalc;
mod shaders;

use std::collections::BTreeMap;

use shaders::probe::{RET_FLOAT, dim};
use vmmate_dxbc::ShaderKind::Pixel;
use vmmate_dxbc::asm::*;
use vmmate_dxbc::msl::bindidx;
use vmmate_dxbc::msl::root::{
    ResClass, RootLayout, RootParam, RootRange, SamplerDesc, StaticSampler, visibility,
};
use vmmate_dxbc::msl::{
    Options, ShaderResources, TextureKind, TranslateError, Translated, translate_root,
    translate_with,
};
use vmmate_dxbc::opcodes::reg;

fn range(class: ResClass, base: u32, space: u32, table_offset: u32) -> RootRange {
    RootRange {
        class,
        base,
        count: 1,
        space,
        table_offset,
    }
}

fn linear_clamp() -> SamplerDesc {
    SamplerDesc {
        filter: 0x15,
        address: [3; 3],
        max_anisotropy: 1,
        max_lod: f32::MAX.to_bits(),
        ..Default::default()
    }
}

/// Every resource of `r` in one descriptor table per class (CBV/SRV/UAV in one, samplers in
/// another), visible to all stages.
fn tables_layout(r: &ShaderResources) -> RootLayout {
    let mut res = Vec::new();
    for b in &r.constant_buffers {
        res.push((ResClass::Cbv, b.register));
    }
    for b in &r.textures {
        res.push((ResClass::Srv, b.register));
    }
    for b in &r.srv_buffers {
        res.push((ResClass::Srv, b.register));
    }
    for b in &r.uavs {
        res.push((ResClass::Uav, b.register));
    }
    let ranges = res
        .iter()
        .enumerate()
        .map(|(i, &(c, reg))| range(c, reg, 0, i as u32 + 3))
        .collect();
    let smp = r
        .samplers
        .iter()
        .enumerate()
        .map(|(i, b)| range(ResClass::Sampler, b.register, 0, i as u32))
        .collect();
    RootLayout {
        params: vec![
            RootParam::Table {
                offset: 0,
                ranges,
                visibility: visibility::ALL,
            },
            RootParam::Table {
                offset: 8,
                ranges: smp,
                visibility: visibility::ALL,
            },
        ],
        ..Default::default()
    }
}

/// Small constant buffers as root constants, others as root CBVs, raw / structured buffers as
/// root SRVs / UAVs, textures and typed UAVs in a table, samplers static (even registers as
/// constexpr samplers, odd ones with a MipLODBias, which keeps a sampler slot).
fn views_layout(r: &ShaderResources) -> RootLayout {
    let mut params = Vec::new();
    fn push(p: RootParam, size: u32, params: &mut Vec<RootParam>, at: &mut u32) {
        params.push(p);
        *at = at.saturating_add(size.div_ceil(8) * 8);
    }
    let mut at = 0u32;
    for b in &r.constant_buffers {
        if b.vec4s <= 16 {
            let num = b.vec4s.max(1) * 4;
            let p = RootParam::Constants {
                offset: at,
                reg: b.register,
                space: 0,
                num,
                visibility: visibility::ALL,
            };
            push(p, num * 4, &mut params, &mut at);
        } else {
            let p = RootParam::View {
                offset: at,
                class: ResClass::Cbv,
                reg: b.register,
                space: 0,
                visibility: visibility::ALL,
            };
            push(p, 8, &mut params, &mut at);
        }
    }
    let mut table = Vec::new();
    for b in &r.textures {
        if matches!(
            b.kind,
            TextureKind::RawBuffer | TextureKind::StructuredBuffer { .. }
        ) {
            let p = RootParam::View {
                offset: at,
                class: ResClass::Srv,
                reg: b.register,
                space: 0,
                visibility: visibility::ALL,
            };
            push(p, 8, &mut params, &mut at);
        } else {
            table.push(range(ResClass::Srv, b.register, 0, table.len() as u32));
        }
    }
    for b in &r.uavs {
        let buffer = matches!(
            b.kind,
            TextureKind::RawBuffer | TextureKind::StructuredBuffer { .. }
        );
        if buffer && r.uav_counters & (1 << b.register) == 0 {
            let p = RootParam::View {
                offset: at,
                class: ResClass::Uav,
                reg: b.register,
                space: 0,
                visibility: visibility::ALL,
            };
            push(p, 8, &mut params, &mut at);
        } else {
            table.push(range(ResClass::Uav, b.register, 0, table.len() as u32));
        }
    }
    if !table.is_empty() {
        let p = RootParam::Table {
            offset: at,
            ranges: table,
            visibility: visibility::ALL,
        };
        push(p, 8, &mut params, &mut at);
    }
    let static_samplers = r
        .samplers
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let mut desc = linear_clamp();
            if b.comparison {
                desc.filter |= 0x80;
                desc.comparison = 4;
            }
            if b.register % 2 == 1 {
                desc.mip_lod_bias = 1.0f32.to_bits();
            }
            StaticSampler {
                reg: b.register,
                space: 0,
                slot: i as u32,
                visibility: visibility::ALL,
                desc: Some(desc),
            }
        })
        .collect();
    RootLayout {
        params,
        static_samplers,
        ..Default::default()
    }
}

/// The fixed indices a root-model function may declare: root arguments, heaps, the stage's
/// auxiliary buffer, sampler slots it reports; no textures.
fn check_indices(name: &str, t: &Translated, sampler_slots: &[(usize, u32)], l: &RootLayout) {
    let buffers = metalc::indices(&t.source, "buffer");
    let allowed = [l.arg_buffer_index, l.heaps_index, bindidx::ROOT_AUX];
    assert!(
        buffers.iter().all(|b| allowed.contains(b)),
        "{name}: buffers {buffers:?}"
    );
    let mut seen = buffers.clone();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), buffers.len(), "{name}: duplicate buffer index");
    assert_eq!(metalc::indices(&t.source, "texture"), vec![], "{name}");
    let samplers = metalc::indices(&t.source, "sampler");
    let want: Vec<u32> = sampler_slots.iter().map(|s| s.1).collect();
    assert_eq!(samplers, want, "{name}: sampler slots");
}

#[test]
fn catalog_translates_in_root_mode_wherever_slots_do() {
    let mut slot_ok = 0;
    let mut root_ok = BTreeMap::<&str, usize>::new();
    let mut failures = BTreeMap::<String, Vec<String>>::new();
    let mut msl = Vec::new();
    for (name, bytes) in shaders::all() {
        let Ok(slot) = translate_with(&bytes, Options::default()) else {
            continue;
        };
        slot_ok += 1;
        for (tag, layout) in [
            ("tables", tables_layout(&slot.resources)),
            ("views", views_layout(&slot.resources)),
        ] {
            match translate_root(&bytes, Options::default(), &layout) {
                Ok((t, b)) => {
                    check_indices(&name, &t, &b.sampler_slots, &layout);
                    *root_ok.entry(tag).or_default() += 1;
                    msl.push((format!("{tag}_{name}"), t.source));
                }
                Err(e) => {
                    let cause = match &e {
                        TranslateError::Unsupported(m) | TranslateError::Malformed(m) => {
                            m.split(" (").next().unwrap_or(m).to_string()
                        }
                        TranslateError::Container(m) => m.clone(),
                    };
                    failures
                        .entry(cause)
                        .or_default()
                        .push(format!("{tag} {name}: {e}"));
                }
            }
        }
    }
    eprintln!("slot model: {slot_ok}; root model: {root_ok:?}; failures by cause: {failures:#?}");
    assert!(slot_ok > 50, "catalog shrank: {slot_ok}");
    assert!(failures.is_empty(), "root-model failures: {failures:#?}");
    if let Some(errors) = metalc::compile("dxbc-root", &msl) {
        assert!(errors.is_empty(), "xcrun metal: {errors:#?}");
        eprintln!(
            "compiled {} root-model functions with xcrun metal",
            msl.len()
        );
    }
}

/// HelloTexture's pixel shader shape: t0 through a pixel-visible SRV table, s0 a static point
/// sampler with border addressing.
#[test]
fn pixel_texture_table_and_constexpr_static_sampler() {
    let bytes = shaders::tex::sample_2d("sample");
    let l = RootLayout {
        params: vec![
            RootParam::Table {
                offset: 0,
                ranges: vec![range(ResClass::Srv, 0, 0, 0)],
                visibility: visibility::PIXEL,
            },
            RootParam::Constants {
                offset: 8,
                reg: 0,
                space: 0,
                num: 4,
                visibility: visibility::PIXEL,
            },
        ],
        static_samplers: vec![StaticSampler {
            reg: 0,
            space: 0,
            slot: 0,
            visibility: visibility::PIXEL,
            desc: Some(SamplerDesc {
                address: [4; 3],
                comparison: 1,
                max_lod: f32::MAX.to_bits(),
                ..Default::default()
            }),
        }],
        ..Default::default()
    };
    let (t, b) = translate_root(&bytes, Options::default(), &l).unwrap();
    let s = &t.source;
    assert!(
        s.contains("constant VmmRoot &vmm_root [[buffer(0)]]"),
        "{s}"
    );
    assert!(
        s.contains("constant VmmHeaps &vmm_heaps [[buffer(1)]]"),
        "{s}"
    );
    assert!(s.contains("constexpr sampler vmm_ss0_0(coord::normalized, s_address::clamp_to_border, t_address::clamp_to_border, r_address::clamp_to_border, border_color::transparent_black, mag_filter::nearest, min_filter::nearest, mip_filter::nearest, lod_clamp(0.0f, 3.4028235e38f));"), "{s}");
    assert!(s.contains("sampler s0 = vmm_ss0_0;"), "{s}");
    assert!(s.contains("ulong vmm_hi_t0w = ulong(vmm_root.p0) + 0ul; uint vmm_hi_t0 = vmm_hi_t0w < ulong(vmm_heaps.res_count) ? uint(vmm_hi_t0w) : 0u;"), "{s}");
    assert!(s.contains("texture2d<float> t0 = ((device const VmmRecT_texture2d_float_ *)vmm_heaps.res)[vmm_hi_t0].t;"), "{s}");
    assert!(s.contains("cb0[0] = as_type<float4>(uint4(vmm_root.p1[0], vmm_root.p1[1], vmm_root.p1[2], vmm_root.p1[3]));"), "{s}");
    assert_eq!(b.sampler_slots, vec![]);
    assert_eq!(
        t.resources,
        ShaderResources {
            sample_pairs: vec![(0, 0)],
            ..Default::default()
        }
    );
    // a vertex-only table is not visible to the pixel shader
    let mut vs_only = l.clone();
    if let RootParam::Table { visibility: v, .. } = &mut vs_only.params[0] {
        *v = visibility::VERTEX;
    }
    match translate_root(&bytes, Options::default(), &vs_only) {
        Err(TranslateError::Unsupported(m)) => {
            assert!(m.contains("not in the root signature"), "{m}")
        }
        r => panic!("{r:?}"),
    }
    // a MipLODBias keeps the sampler slot
    let mut biased = l.clone();
    if let Some(d) = &mut biased.static_samplers[0].desc {
        d.mip_lod_bias = 0.5f32.to_bits();
    }
    biased.static_samplers[0].slot = 3;
    let (t, b) = translate_root(&bytes, Options::default(), &biased).unwrap();
    assert!(
        t.source.contains("sampler vmm_ss0_0 [[sampler(3)]]"),
        "{}",
        t.source
    );
    assert_eq!(b.sampler_slots, vec![(0, 3)]);
}

#[test]
fn vertex_z_bias_uses_the_auxiliary_buffer() {
    let bytes = shaders::fullscreen_vs();
    let opts = Options {
        z_bias: true,
        ..Default::default()
    };
    let (t, _) = translate_root(&bytes, opts, &RootLayout::default()).unwrap();
    assert!(
        t.source.contains(&format!(
            "constant float &vmm_zbias [[buffer({})]]",
            bindidx::ROOT_AUX
        )),
        "{}",
        t.source
    );
}

/// An SM 5.1 pixel shader: cb (id 0) = b3 space 2 as a root CBV, T0 = t5 space 7 through a
/// table, S0 = s1 space 0 static. `upper`: the texture range's last register; `dynamic`:
/// index the texture with r0.x.
fn ps51(upper: u32, dynamic: bool) -> Vec<u8> {
    let mut a = Asm::new(Pixel, 5, 1);
    a.full(
        "dcl_constant_buffer",
        0,
        &[],
        &[Opnd::src(reg::CONSTANT_BUFFER, &[0, 3, 3], "xyzw")],
        &[1, 2],
    );
    a.full(
        "dcl_sampler",
        0,
        &[],
        &[Opnd::bare(reg::SAMPLER, &[0, 1, 1])],
        &[0],
    );
    a.full(
        "dcl_resource",
        dim::TEX2D,
        &[],
        &[Opnd::bare(reg::RESOURCE, &[0, 5, upper])],
        &[RET_FLOAT, 7],
    );
    a.full("dcl_temps", 0, &[], &[], &[1]);
    let tex = if dynamic {
        Opnd::new(
            reg::RESOURCE,
            4,
            (1, 0xe4),
            &[Idx::Imm(0), Idx::Rel(5, Opnd::sel1(reg::TEMP, &[0], "x"))],
        )
    } else {
        Opnd::src(reg::RESOURCE, &[0, 5], "xyzw")
    };
    a.ins(
        "mul",
        &[
            r(0, "xy"),
            v(0, "xyxx"),
            Opnd::src(reg::CONSTANT_BUFFER, &[0, 3, 0], "xyxx"),
        ],
    );
    a.ins(
        "sample",
        &[
            o(0, "xyzw"),
            rs(0, "xyxx"),
            tex,
            Opnd::bare(reg::SAMPLER, &[0, 1]),
        ],
    );
    a.ins("ret", &[]);
    shader(
        &[Sig::f("TEXCOORD", 0, 0, 0, 0x3)],
        &[Sig::f("SV_Target", 0, 0, 0, 0xf)],
        &a,
    )
}

fn layout51() -> RootLayout {
    RootLayout {
        params: vec![
            RootParam::View {
                offset: 0,
                class: ResClass::Cbv,
                reg: 3,
                space: 2,
                visibility: visibility::ALL,
            },
            RootParam::Table {
                offset: 8,
                ranges: vec![RootRange {
                    class: ResClass::Srv,
                    base: 4,
                    count: 8,
                    space: 7,
                    table_offset: 2,
                }],
                visibility: visibility::PIXEL,
            },
        ],
        static_samplers: vec![StaticSampler {
            reg: 1,
            space: 0,
            slot: 0,
            visibility: visibility::ALL,
            desc: Some(linear_clamp()),
        }],
        ..Default::default()
    }
}

#[test]
fn sm51_spaces_translate_and_arrays_are_refused() {
    let l = layout51();
    let (t, _) = translate_root(&ps51(5, false), Options::default(), &l).unwrap();
    let s = &t.source;
    // id 0 of each class, at its register and space
    assert!(
        s.contains("constant float4 *cb0 = (constant float4 *)vmm_root.p0;"),
        "{s}"
    );
    // t5 is the range's second register: table offset 2 + 1
    assert!(
        s.contains("ulong vmm_hi_t0w = ulong(vmm_root.p1) + 3ul;"),
        "{s}"
    );
    assert!(s.contains("sampler s0 = vmm_ss0_1;"), "{s}");
    assert!(s.contains("cb0[0]"), "{s}");
    let mut msl = vec![("sm51".to_string(), t.source.clone())];
    // a register space the root signature does not have
    let mut other = l.clone();
    if let RootParam::View { space, .. } = &mut other.params[0] {
        *space = 0;
    }
    assert!(matches!(
        translate_root(&ps51(5, false), Options::default(), &other),
        Err(TranslateError::Unsupported(m)) if m.contains("Cbv register 3 space 2")
    ));
    for (bytes, why) in [
        (ps51(8, false), "SM 5.1 resource arrays"),
        (ps51(5, true), "SM 5.1 dynamic indexing"),
    ] {
        match translate_root(&bytes, Options::default(), &l) {
            Err(TranslateError::Unsupported(m)) => assert!(m.contains(why), "{m}"),
            r => panic!("{why}: {r:?}"),
        }
    }
    // the slot model keeps refusing SM 5.1 only through its callers; root mode is the path
    let (t, _) = translate_root(
        &shaders::tex::sample_2d("sample"),
        Options::default(),
        &tables_layout(
            &translate_with(&shaders::tex::sample_2d("sample"), Options::default())
                .unwrap()
                .resources,
        ),
    )
    .unwrap();
    msl.push(("sm50".to_string(), t.source));
    if let Some(errors) = metalc::compile("dxbc-sm51", &msl) {
        assert!(errors.is_empty(), "xcrun metal: {errors:#?}");
    }
}

/// A root-model compute loop still spends the loop budget (the hang
/// protection, `vmm_spin`, without the slot model's hit report), and a globallycoherent typed
/// UAV in a descriptor table is declared device-coherent like the raw and structured ones.
#[test]
fn root_compute_keeps_the_loop_budget_and_coherent_typed_uavs() {
    use vmmate_dxbc::msl::{coherent, loop_budget, loop_budget_head};
    let root = |bytes: &[u8]| {
        let slot = translate_with(bytes, Options::default()).expect("slot model");
        translate_root(bytes, Options::default(), &tables_layout(&slot.resources))
            .expect("root model")
            .0
            .source
    };
    if let Some(head) = loop_budget_head(loop_budget(), false) {
        let src = root(&shaders::cs::barrier_loops());
        let lines: Vec<&str> = src.lines().map(str::trim).collect();
        let heads = lines
            .windows(2)
            .filter(|w| w[0] == "while (true) {" && w[1] == head)
            .count();
        assert_eq!(heads, 2, "the two divergent loops spend vmm_spin:\n{src}");
        assert!(
            !src.contains("vmm_lh"),
            "no hit report in the root model:\n{src}"
        );
    }
    if coherent() {
        let src = root(&shaders::cs::coherent_uavs());
        for want in [
            "texture2d<uint, access::read_write, memory_coherence::memory_coherence_device> u3 = ",
            "texture2d<uint, access::write> u4 = ",
        ] {
            assert!(src.contains(want), "missing {want}:\n{src}");
        }
    }
}
