//! Metal GPU tests: over-budget render passes and pipelines must never panic,
//! and a failed pass must not corrupt G1 untracked state or subsequent passes on the same
//! CommandBuffer.
//!
//! Compile-only locally (`--no-run`); execute via the GPU queue runner.
#![cfg(target_os = "macos")]

use vmmate_metal::{
    ColorTarget, Device, Layers, Load, Mtl4Pass, PassColor, PipelineDesc, PixelFormat, Pool,
    RenderEncoderOptions, RenderPass, RenderPassError, StorageMode, StoreAction, TextureDesc,
    TextureType, TextureUsage,
};

fn rt_tex(
    dev: &Device,
    fmt: PixelFormat,
    samples: u32,
    storage: StorageMode,
) -> vmmate_metal::Texture {
    dev.new_texture(&TextureDesc {
        ty: if samples > 1 {
            TextureType::D2Multisample
        } else {
            TextureType::D2
        },
        format: fmt,
        width: 16,
        height: 16,
        depth: 1,
        levels: 1,
        slices: 1,
        samples,
        usage: TextureUsage::RENDER_TARGET,
        storage,
        cpu_optimized: false,
    })
    .expect("create RT texture")
}

#[test]
fn over_budget_pass_and_pipeline_never_panic() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = Device::system_default().expect("Metal device");
    let limits = dev.tile_limits();
    let queue = dev.new_queue().expect("queue");
    let _ = queue.enable_untracked();

    // 9 color attachments must be rejected cleanly before ObjC subscripting.
    let nine: Vec<_> = (0..9)
        .map(|_| rt_tex(&dev, PixelFormat::Rgba8Unorm, 1, StorageMode::Private))
        .collect();
    {
        let mut cb = queue.command_buffer();
        let targets: Vec<_> = nine
            .iter()
            .map(|t| {
                Some(ColorTarget {
                    texture: t,
                    load: Load::Clear([0.0; 4]),
                    layers: Layers::SINGLE,
                })
            })
            .collect();
        let err = cb
            .try_render_pass(&RenderPass::colors(&targets))
            .err()
            .expect("9 color attachments must fail cleanly");
        assert_eq!(
            err,
            RenderPassError::TooManyColorAttachments { count: 9, max: 8 }
        );
        assert!(!cb.in_render_pass());
        cb.commit();
        cb.wait().expect("cb wait");
    }

    // Probe 4x, 5x, 8x Rgba32Float at 1x and 4x MSAA (Falsification Box for Apple7-11 cutoff):
    // must NEVER panic; subsequent valid pass on the SAME CommandBuffer must render exact pixels.
    let mut sample_counts = vec![1u32];
    if dev.supports_sample_count(4) {
        sample_counts.push(4);
    }

    let ok_rt = rt_tex(&dev, PixelFormat::Rgba8Unorm, 1, StorageMode::Shared);
    for &samples in &sample_counts {
        let wide: Vec<_> = (0..8)
            .map(|_| {
                rt_tex(
                    &dev,
                    PixelFormat::Rgba32Float,
                    samples,
                    StorageMode::Private,
                )
            })
            .collect();
        for n in [4usize, 5, 8] {
            let mut cb = queue.command_buffer();
            let targets: Vec<_> = wide[..n]
                .iter()
                .map(|t| {
                    Some(ColorTarget {
                        texture: t,
                        load: Load::Clear([0.0; 4]),
                        layers: Layers::SINGLE,
                    })
                })
                .collect();
            let res = cb.try_render_pass_deferred(&RenderPass::colors(&targets));
            match res {
                Ok(_) => {
                    eprintln!(
                        "tile_budget probe Apple{}: {}x Rgba32Float {}x MSAA ({} B/sample, {} B/px) -> Ok",
                        limits.apple_family,
                        n,
                        samples,
                        n * 16,
                        n * 16 * samples as usize
                    );
                    cb.end_encoding();
                }
                Err(e) => {
                    eprintln!(
                        "tile_budget probe Apple{}: {}x Rgba32Float {}x MSAA -> Err({e})",
                        limits.apple_family, n, samples
                    );
                    assert!(
                        !cb.in_render_pass(),
                        "failed try_render_pass must leave no encoder open"
                    );
                }
            }
            // Subsequent valid pass on the SAME CommandBuffer verifies G1 untracked + counters
            // remained intact even after a nil encoder.
            let clear = [0.25, 0.5, 0.75, 1.0];
            cb.try_render_pass(&RenderPass::colors(&[Some(ColorTarget {
                texture: &ok_rt,
                load: Load::Clear(clear),
                layers: Layers::SINGLE,
            })]))
            .expect("valid pass after probe must open cleanly");
            cb.end_encoding();
            cb.commit();
            cb.wait().expect("cb wait");
            let px = ok_rt.read_all().expect("read_all");
            assert_eq!(&px[..4], &[64, 128, 191, 255]);
        }
    }

    // Pipeline probes: never panic / throw, return clean Ok or Err with enriched diagnostics.
    let lib = dev
        .compile(
            "#include <metal_stdlib>\nusing namespace metal;\n\
             vertex float4 vs_main(uint vid [[vertex_id]]) { return float4(0,0,0,1); }\n\
             struct Out { float4 c0 [[color(0)]]; float4 c1 [[color(1)]]; float4 c2 [[color(2)]]; \
             float4 c3 [[color(3)]]; float4 c4 [[color(4)]]; float4 c5 [[color(5)]]; \
             float4 c6 [[color(6)]]; float4 c7 [[color(7)]]; };\n\
             fragment Out ps_main() { Out o = {}; return o; }\n",
        )
        .expect("compile 8-RT MSL");
    let vs = lib.function("vs_main").expect("vs_main");
    let ps = lib.function("ps_main").expect("ps_main");
    for &samples in &sample_counts {
        for n in [4usize, 5, 8] {
            let colors = vec![Some(PixelFormat::Rgba32Float); n];
            let res = dev.new_render_pipeline(&PipelineDesc {
                vertex: &vs,
                fragment: Some(&ps),
                colors: &colors,
                depth: None,
                blend: &[],
                alpha_to_coverage: false,
                samples,
                input_primitive: None,
                attributes: &[],
                layouts: &[],
            });
            eprintln!(
                "tile_budget pipeline Apple{}: {}x Rgba32Float {}x MSAA -> {}",
                limits.apple_family,
                n,
                samples,
                if res.is_ok() { "Ok" } else { "Err" }
            );
        }
    }

    // Metal 4 probe when available: never panic, returns clean Ok or Err.
    if dev.mtl4_commands_unavailable().is_none() {
        let alloc = dev.new_mtl4_allocator().expect("mtl4 allocator");
        let mut cb4 = dev.new_mtl4_command_buffer().expect("mtl4 cb");
        let wide: Vec<_> = (0..8)
            .map(|_| rt_tex(&dev, PixelFormat::Rgba32Float, 1, StorageMode::Private))
            .collect();
        cb4.begin(&alloc).expect("mtl4 begin");
        let cols: Vec<_> = wide
            .iter()
            .map(|t| {
                Some(PassColor {
                    texture: t,
                    level: 0,
                    slice: 0,
                    load: Load::Clear([0.0; 4]),
                    store: StoreAction::Store,
                    resolve: None,
                })
            })
            .collect();
        let res = cb4.render_pass(
            &Mtl4Pass {
                colors: &cols,
                ..Mtl4Pass::default()
            },
            RenderEncoderOptions::NONE,
        );
        eprintln!(
            "tile_budget mtl4 Apple{}: 8x Rgba32Float 1x -> {}",
            limits.apple_family,
            if res.is_ok() { "Ok" } else { "Err" }
        );
        cb4.end_encoding();
        let _ = cb4.end();
    }
}
