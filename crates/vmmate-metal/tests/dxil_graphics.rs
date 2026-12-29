//! A translated DXIL vertex + pixel shader pair drawn on the GPU (slot binding model):
//! SV_VertexID, linkage by semantic, perspective-correct interpolation, D3D's SV_Position.w,
//! nointerpolation integers and a pixel shader cbuffer. Shaders:
//! crates/vmmate-dxil/tests/hlsl/gfx_exec.hlsl.
#![cfg(target_os = "macos")]

#[path = "support/raw.rs"]
mod raw;

use vmmate_metal::{Device, PipelineDesc, PixelFormat, Pool, StorageMode, TextureUsage};

fn cso(name: &str) -> Option<Vec<u8>> {
    std::fs::read(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../vmmate-dxil/tests/corpus/feature")
            .join(format!("{name}.cso")),
    )
    .ok()
}

#[test]
fn fullscreen_triangle_interpolates_like_d3d() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let (Some(vsb), Some(psb)) = (cso("gfx_exec-VSMain"), cso("gfx_exec-PSMain")) else {
        return;
    };
    let dev = Device::system_default().unwrap();
    let opts = vmmate_dxil::Options::default();
    let vt = vmmate_dxil::translate(&vsb, &opts).unwrap();
    let pt = vmmate_dxil::translate(&psb, &opts).unwrap();
    assert!(vt.vertex_inputs.is_empty());
    let vs = dev
        .compile(&vt.source)
        .and_then(|l| l.function(&vt.entry))
        .unwrap_or_else(|e| panic!("{e}\n{}", vt.source));
    let ps = dev
        .compile(&pt.source)
        .and_then(|l| l.function(&pt.entry))
        .unwrap_or_else(|e| panic!("{e}\n{}", pt.source));
    let fmt = PixelFormat::Rgba32Float;
    let pipe = dev
        .new_render_pipeline(&PipelineDesc {
            vertex: &vs,
            fragment: Some(&ps),
            colors: &[Some(fmt)],
            depth: None,
            blend: &[],
            alpha_to_coverage: false,
            samples: 1,
            input_primitive: None,
            attributes: &[],
            layouts: &[],
        })
        .unwrap_or_else(|e| panic!("pipeline: {e}"));
    let (w, h) = (8u32, 4u32);
    let target = dev
        .new_texture_2d(fmt, w, h, TextureUsage::RENDER_TARGET, StorageMode::Shared)
        .unwrap();
    let cb: Vec<u8> = [1.0f32, 0.5, 0.0, 0.0]
        .iter()
        .flat_map(|f| f.to_le_bytes())
        .collect();
    let slot = pt.constant_buffers[0].slot as usize;
    let frag = raw::Bindings {
        bytes: vec![(slot, cb)],
        ..Default::default()
    };
    let queue = dev.new_queue().unwrap();
    raw::draw(queue.raw(), &pipe, &target, &frag, 3);
    let px: Vec<[f32; 4]> = target
        .read_all()
        .unwrap()
        .chunks(16)
        .map(|p| {
            let f = |i: usize| f32::from_le_bytes(p[i * 4..i * 4 + 4].try_into().unwrap());
            [f(0), f(1), f(2), f(3)]
        })
        .collect();
    for y in 0..h as usize {
        for x in 0..w as usize {
            let p = px[y * w as usize + x];
            let u = (x as f32 + 0.5) / w as f32;
            let v = (y as f32 + 0.5) / h as f32;
            let close = |a: f32, b: f32| (a - b).abs() < 1e-4;
            assert!(
                close(p[0], u) && close(p[1], v * 0.5) && close(p[2], 2.0) && close(p[3], 7.5),
                "pixel ({x}, {y}) = {p:?}, want ({u}, {}, 2, 7.5)\n{}\n{}",
                v * 0.5,
                vt.source,
                pt.source
            );
        }
    }
}
