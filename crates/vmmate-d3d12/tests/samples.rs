//! The D3D12 smoke samples' shaders (tests/d3d12/cso: DirectX-Graphics-Samples HelloWorld
//! shaders.hlsl compiled to SM5.0 DXBC by tests/d3d12/hlslc.c) translate to MSL, and a root
//! signature like the samples' serializes into a container both parsers accept.

use std::path::PathBuf;

fn cso_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/d3d12/cso")
}

#[test]
fn sample_shaders_translate() {
    let mut n = 0;
    for s in std::fs::read_dir(cso_dir()).unwrap() {
        let s = s.unwrap().path();
        for f in std::fs::read_dir(&s).unwrap() {
            let f = f.unwrap().path();
            let bytes = std::fs::read(&f).unwrap();
            let c = vmmate_dxbc::Container::parse(&bytes).unwrap();
            assert!(c.chunk(b"DXIL").is_none(), "{}: DXBC expected", f.display());
            if let Err(e) = vmmate_dxbc::msl::translate(&bytes) {
                panic!("{}: {e}", f.display());
            }
            n += 1;
        }
    }
    assert_eq!(n, 8, "four samples, two shaders each");
}

#[test]
fn hello_texture_root_signature() {
    use vmmate_d3d12::layout::{Binding, Layout};
    use vmmate_d3d12::rootsig::*;
    // HelloTexture: one SRV table (t0, pixel) and a static point sampler (s0, pixel)
    let rs = RootSignature {
        version: 2,
        flags: 1,
        params: vec![RootParam {
            param: Param::Table(vec![Range {
                kind: RangeKind::Srv,
                count: 1,
                base: 0,
                space: 0,
                flags: 4, // DATA_STATIC
                offset: OFFSET_APPEND,
            }]),
            visibility: vis::PIXEL,
        }],
        samplers: vec![StaticSampler {
            address: [4, 4, 4], // BORDER
            max_lod: f32::MAX.to_bits(),
            comparison: 1,
            visibility: vis::PIXEL,
            ..Default::default()
        }],
    };
    let blob = rs.serialize().unwrap();
    assert_eq!(RootSignature::parse(&blob).unwrap(), rs);
    let l = Layout::new(&rs);
    let Binding::Table(t) = &l.params[0].binding else {
        panic!()
    };
    assert_eq!((t[0].reg, t[0].count, t[0].offset), (0, 1, 0));
}

#[path = "../../vmmate-dxbc/tests/metalc.rs"]
mod metalc;

/// Each sample's root signature as the translators' root layout (DirectX-Graphics-Samples
/// HelloWorld: Triangle and Bundles have empty root signatures, ConstBuffers one vertex-visible
/// CBV table, Texture one pixel-visible SRV table and a static point sampler with border
/// addressing).
fn sample_root_layout(sample: &str) -> vmmate_dxbc::msl::root::RootLayout {
    use vmmate_dxbc::msl::root::*;
    let table = |class, vis| RootParam::Table {
        offset: 0,
        ranges: vec![RootRange {
            class,
            base: 0,
            count: 1,
            space: 0,
            table_offset: 0,
        }],
        visibility: vis,
    };
    match sample {
        "HelloConstBuffers" => RootLayout {
            params: vec![table(ResClass::Cbv, visibility::VERTEX)],
            ..Default::default()
        },
        "HelloTexture" => RootLayout {
            params: vec![table(ResClass::Srv, visibility::PIXEL)],
            static_samplers: vec![StaticSampler {
                reg: 0,
                space: 0,
                slot: 0,
                visibility: visibility::PIXEL,
                desc: Some(SamplerDesc {
                    filter: 0,
                    address: [4; 3],
                    comparison: 1,
                    border: 0,
                    max_lod: f32::MAX.to_bits(),
                    ..Default::default()
                }),
            }],
            ..Default::default()
        },
        _ => RootLayout::default(),
    }
}

#[test]
fn sample_shaders_translate_in_root_mode_and_compile_offline() {
    let mut msl = Vec::new();
    for s in std::fs::read_dir(cso_dir()).unwrap() {
        let s = s.unwrap().path();
        let sample = s.file_name().unwrap().to_string_lossy().to_string();
        let layout = sample_root_layout(&sample);
        for f in std::fs::read_dir(&s).unwrap() {
            let f = f.unwrap().path();
            let bytes = std::fs::read(&f).unwrap();
            let (t, b) = vmmate_dxbc::msl::translate_root(&bytes, Default::default(), &layout)
                .unwrap_or_else(|e| panic!("{}: {e}", f.display()));
            assert_eq!(b.sampler_slots, vec![], "{}", f.display());
            let buffers = metalc::indices(&t.source, "buffer");
            assert!(
                buffers.iter().all(|&i| i <= 1),
                "{}: {buffers:?}",
                f.display()
            );
            if sample == "HelloTexture" && t.entry == "ps_main" {
                assert!(
                    t.source.contains("constexpr sampler vmm_ss0_0("),
                    "{}",
                    t.source
                );
                assert!(
                    t.source.contains("border_color::transparent_black"),
                    "{}",
                    t.source
                );
            }
            if sample == "HelloConstBuffers" && t.entry == "vs_main" {
                assert!(t.source.contains("constant float4 *cb0 = (constant float4 *)((device const VmmRecCb *)vmm_heaps.res)[vmm_hi_cb0].va;"), "{}", t.source);
                // reads are checked against the descriptor's size (null descriptors read 0)
                assert!(t.source.contains("uint vmm_cbr0 = min(((device const VmmRecCb *)vmm_heaps.res)[vmm_hi_cb0].size / 16u, "), "{}", t.source);
                assert!(t.source.contains(" < vmm_cbr0) ? cb0[min("), "{}", t.source);
            }
            msl.push((format!("{sample}_{}", t.entry), t.source));
        }
    }
    assert_eq!(msl.len(), 8, "four samples, two shaders each");
    if let Some(errors) = metalc::compile("d3d12-samples-root", &msl) {
        assert!(errors.is_empty(), "xcrun metal: {errors:#?}");
    }
}
