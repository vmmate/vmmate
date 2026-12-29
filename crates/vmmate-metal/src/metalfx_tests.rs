//! MetalFX GPU tests (gpu-tests lock: `vmmate_gpulock::gpu_test_guard!`). A synthetic scene
//! with detail above the input's Nyquist limit is point-sampled at the input resolution (with
//! a sub-pixel jitter for the temporal scaler) and the upscaled image is compared with the
//! scene sampled at the output resolution (PSNR).

use super::*;
use crate::{
    Buffer, CommandBuffer, DepthTarget, Layers, Load, PixelFormat, Queue, RenderPass, StorageMode,
};

const IN: (u32, u32) = (96, 64);
const OUT: (u32, u32) = (192, 128);

/// The scene at input-pixel coordinates (u, v), in [0, 1]: two frequencies above the input's
/// Nyquist limit (pi per pixel) but below the output's, plus a slow gradient.
fn scene(u: f32, v: f32) -> f32 {
    let a = (u * 2.2).sin() * (v * 0.6).cos();
    let b = (v * 1.9 + u * 0.4).sin();
    (0.5 + 0.2 * a + 0.2 * b + 0.05 * (u / IN.0 as f32)).clamp(0.0, 1.0)
}

fn halton(mut i: u32, base: u32) -> f32 {
    let (mut f, mut r) = (1.0f32, 0.0f32);
    while i > 0 {
        f /= base as f32;
        r += f * (i % base) as f32;
        i /= base;
    }
    r
}

fn gray_bgra(values: &[f32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|&g| {
            let b = (g * 255.0 + 0.5) as u8;
            [b, b, b, 255]
        })
        .collect()
}

/// f32 -> IEEE half (round toward zero; the test's values are exact in half).
fn half(f: f32) -> u16 {
    let x = f.to_bits();
    let sign = ((x >> 16) & 0x8000) as u16;
    let exp = ((x >> 23) & 0xff) as i32 - 127 + 15;
    if f == 0.0 {
        return sign;
    }
    if exp <= 0 {
        return sign;
    }
    if exp >= 31 {
        return sign | 0x7c00;
    }
    sign | ((exp as u16) << 10) | ((x >> 13) & 0x3ff) as u16
}

fn psnr(a: &[f32], b: &[f32], (w, h): (u32, u32), border: u32) -> f64 {
    let mut sum = 0.0f64;
    let mut n = 0usize;
    for y in border..h - border {
        for x in border..w - border {
            let i = (y * w + x) as usize;
            let d = f64::from(a[i] - b[i]);
            sum += d * d;
            n += 1;
        }
    }
    let mse = sum / n as f64;
    10.0 * (1.0 / mse.max(1e-12)).log10()
}

/// The reference image at output resolution, with the scene moved by `offset` input pixels.
fn reference(offset: (f32, f32)) -> Vec<f32> {
    let s = IN.0 as f32 / OUT.0 as f32;
    let mut v = Vec::with_capacity((OUT.0 * OUT.1) as usize);
    for y in 0..OUT.1 {
        for x in 0..OUT.0 {
            let (u, w) = ((x as f32 + 0.5) * s, (y as f32 + 0.5) * s);
            v.push(scene(u - offset.0, w - offset.1));
        }
    }
    v
}

/// The input image: each pixel samples the scene at its centre plus `jitter`.
fn input(offset: (f32, f32), jitter: (f32, f32)) -> Vec<f32> {
    let mut v = Vec::with_capacity((IN.0 * IN.1) as usize);
    for y in 0..IN.1 {
        for x in 0..IN.0 {
            let (u, w) = (x as f32 + 0.5 + jitter.0, y as f32 + 0.5 + jitter.1);
            v.push(scene(u - offset.0, w - offset.1));
        }
    }
    v
}

fn read_gray(dev: &Device, q: &Queue, t: &Texture) -> Vec<f32> {
    let (w, h) = (t.width(), t.height());
    let row = w as usize * 4;
    let buf: Buffer = dev.new_buffer(row * h as usize).expect("readback buffer");
    let mut cb: CommandBuffer = q.command_buffer();
    cb.blit()
        .copy_texture_to_buffer(t, 0, 0, (0, 0, w, h), &buf, 0, row)
        .expect("copy out");
    cb.commit();
    cb.wait().expect("readback");
    let mut bytes = vec![0u8; row * h as usize];
    buf.read(0, &mut bytes).expect("read");
    bytes.chunks(4).map(|p| f32::from(p[1]) / 255.0).collect()
}

fn private_output(dev: &Device, usage: TextureUsage) -> Texture {
    dev.new_texture_2d(
        PixelFormat::Bgra8Unorm,
        OUT.0,
        OUT.1,
        usage | TextureUsage::SHADER_READ,
        StorageMode::Private,
    )
    .expect("output texture")
}

#[test]
fn caps_are_detected_at_run_time() {
    vmmate_gpulock::gpu_test_guard!();
    let dev = Device::system_default().expect("Metal device");
    let c = dev.metalfx_caps();
    // every Apple Silicon GPU (M1 = Apple7) on macOS 13+ has the spatial scaler
    assert!(c.spatial, "{c:?}");
    assert!(c.temporal_min_scale >= 1.0 && c.temporal_max_scale >= c.temporal_min_scale);
    if !c.temporal {
        assert!(!c.reactive_mask && !c.output_res_motion && !c.jittered_motion);
    }
}

#[test]
fn spatial_upscale_is_close_to_the_reference() {
    vmmate_gpulock::gpu_test_guard!();
    let dev = Device::system_default().expect("Metal device");
    let q = dev.new_queue().expect("queue");
    let desc = SpatialDesc {
        color: PixelFormat::Bgra8Unorm,
        output: PixelFormat::Bgra8Unorm,
        input: IN,
        output_size: OUT,
        mode: ColorMode::Perceptual,
    };
    let mut s = SpatialScaler::new(&dev, &desc).expect("spatial scaler");
    let color = dev
        .new_texture_2d(
            PixelFormat::Bgra8Unorm,
            IN.0,
            IN.1,
            s.color_usage() | TextureUsage::SHADER_READ,
            StorageMode::Shared,
        )
        .expect("color");
    // a smooth scene (below the input's Nyquist limit): spatial scaling can reconstruct it
    let smooth: Vec<f32> = (0..IN.1)
        .flat_map(|y| {
            (0..IN.0).map(move |x| {
                0.5 + 0.3 * ((x as f32 + 0.5) * 0.3).sin() * ((y as f32 + 0.5) * 0.2).cos()
            })
        })
        .collect();
    color
        .upload((0, 0, IN.0, IN.1), &gray_bgra(&smooth), IN.0 as usize * 4)
        .expect("upload");
    let out = private_output(&dev, s.output_usage());
    let mut cb = q.command_buffer();
    s.encode(&mut cb, &color, &out, IN).expect("encode");
    cb.commit();
    cb.wait().expect("spatial upscale");
    let got = read_gray(&dev, &q, &out);
    let want: Vec<f32> = (0..OUT.1)
        .flat_map(|y| {
            (0..OUT.0).map(move |x| {
                let (u, v) = ((x as f32 + 0.5) * 0.5, (y as f32 + 0.5) * 0.5);
                0.5 + 0.3 * (u * 0.3).sin() * (v * 0.2).cos()
            })
        })
        .collect();
    let p = psnr(&got, &want, OUT, 4);
    assert!(p > 30.0, "spatial PSNR {p:.1} dB");
    // a texture of another size is refused, not passed to MetalFX
    let small = dev
        .new_texture_2d(
            PixelFormat::Bgra8Unorm,
            8,
            8,
            TextureUsage::SHADER_READ,
            StorageMode::Shared,
        )
        .expect("small");
    let mut cb = q.command_buffer();
    assert!(s.encode(&mut cb, &small, &out, (8, 8)).is_err());
    assert!(s.encode(&mut cb, &color, &out, (IN.0 + 1, IN.1)).is_err());
}

/// One temporal run of `frames` frames: the scene moves `velocity` input pixels per frame,
/// the game's jitter is Halton(2, 3) - 0.5, MetalFX gets `jitter_sign` times it and motion
/// vectors `mv_sign` times the true ones (current -> previous). PSNR of the last output.
fn temporal_run(jitter_sign: f32, mv_sign: f32, velocity: (f32, f32), frames: u32) -> Option<f64> {
    let dev = Device::system_default().expect("Metal device");
    if !dev.metalfx_caps().temporal {
        return None;
    }
    let q = dev.new_queue().expect("queue");
    let desc = TemporalDesc {
        color: PixelFormat::Bgra8Unorm,
        depth: PixelFormat::Depth32Float,
        motion: PixelFormat::Rg16Float,
        output: PixelFormat::Bgra8Unorm,
        reactive: None,
        input: IN,
        output_size: OUT,
        auto_exposure: false,
        dynamic: false,
        output_res_motion: false,
        jittered_motion: false,
    };
    let mut s = TemporalScaler::new(&dev, &desc).expect("temporal scaler");
    let color = dev
        .new_texture_2d(
            PixelFormat::Bgra8Unorm,
            IN.0,
            IN.1,
            s.color_usage() | TextureUsage::SHADER_READ,
            StorageMode::Shared,
        )
        .expect("color");
    let depth = dev
        .new_texture_2d(
            PixelFormat::Depth32Float,
            IN.0,
            IN.1,
            s.depth_usage() | TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET,
            StorageMode::Private,
        )
        .expect("depth");
    let motion = dev
        .new_texture_2d(
            PixelFormat::Rg16Float,
            IN.0,
            IN.1,
            s.motion_usage() | TextureUsage::SHADER_READ,
            StorageMode::Shared,
        )
        .expect("motion");
    let out = private_output(&dev, s.output_usage());
    let mv = [half(-velocity.0 * mv_sign), half(-velocity.1 * mv_sign)];
    let mv_bytes: Vec<u8> = (0..IN.0 * IN.1)
        .flat_map(|_| [mv[0].to_le_bytes(), mv[1].to_le_bytes()].concat())
        .collect();
    motion
        .upload((0, 0, IN.0, IN.1), &mv_bytes, IN.0 as usize * 4)
        .expect("motion upload");
    let mut offset = (0.0f32, 0.0f32);
    for frame in 0..frames {
        offset = (velocity.0 * frame as f32, velocity.1 * frame as f32);
        let j = (
            halton(frame % 16 + 1, 2) - 0.5,
            halton(frame % 16 + 1, 3) - 0.5,
        );
        color
            .upload(
                (0, 0, IN.0, IN.1),
                &gray_bgra(&input(offset, j)),
                IN.0 as usize * 4,
            )
            .expect("color upload");
        let mut cb = q.command_buffer();
        let pass = RenderPass {
            colors: &[],
            depth: Some(DepthTarget {
                texture: &depth,
                depth: Load::Clear(0.5),
                stencil: Load::DontCare,
                layers: Layers::SINGLE,
            }),
            empty_size: None,
        };
        cb.render_pass(&pass);
        s.encode(
            &mut cb,
            &TemporalFrame {
                color: &color,
                depth: &depth,
                motion: &motion,
                output: &out,
                exposure: None,
                reactive: None,
                content: IN,
                jitter: (j.0 * jitter_sign, j.1 * jitter_sign),
                motion_scale: (1.0, 1.0),
                pre_exposure: 1.0,
                reset: frame == 0,
                depth_reversed: false,
            },
        )
        .expect("temporal encode");
        cb.commit();
        cb.wait().expect("temporal upscale");
    }
    let got = read_gray(&dev, &q, &out);
    Some(psnr(&got, &reference(offset), OUT, 6))
}

#[test]
fn temporal_jitter_sign_is_pinned() {
    vmmate_gpulock::gpu_test_guard!();
    let Some(right) = temporal_run(METALFX_JITTER_SIGN, 1.0, (0.0, 0.0), 32) else {
        eprintln!("no MetalFX temporal scaler on this GPU: skipped");
        return;
    };
    let wrong = temporal_run(-METALFX_JITTER_SIGN, 1.0, (0.0, 0.0), 32).expect("temporal");
    eprintln!(
        "static scene: jitter sign {METALFX_JITTER_SIGN}: {right:.2} dB, opposite {wrong:.2} dB"
    );
    assert!(right > wrong + 0.5, "{right:.2} vs {wrong:.2} dB");
    assert!(right > 22.0, "temporal PSNR {right:.2} dB");
}

#[test]
fn temporal_motion_vectors_point_to_the_previous_frame() {
    vmmate_gpulock::gpu_test_guard!();
    let v = (0.75, 0.5);
    let Some(right) = temporal_run(METALFX_JITTER_SIGN, 1.0, v, 32) else {
        eprintln!("no MetalFX temporal scaler on this GPU: skipped");
        return;
    };
    let wrong = temporal_run(METALFX_JITTER_SIGN, -1.0, v, 32).expect("temporal");
    eprintln!("moving scene: MVs current->previous {right:.2} dB, reversed {wrong:.2} dB");
    assert!(right > wrong + 0.5, "{right:.2} vs {wrong:.2} dB");
    assert!(right > 20.0, "temporal PSNR {right:.2} dB");
}

#[test]
fn temporal_frames_are_checked_before_metalfx_sees_them() {
    vmmate_gpulock::gpu_test_guard!();
    let dev = Device::system_default().expect("Metal device");
    if !dev.metalfx_caps().temporal {
        return;
    }
    let desc = TemporalDesc {
        color: PixelFormat::Bgra8Unorm,
        depth: PixelFormat::Depth32Float,
        motion: PixelFormat::Rg16Float,
        output: PixelFormat::Bgra8Unorm,
        reactive: None,
        input: IN,
        output_size: OUT,
        auto_exposure: false,
        dynamic: false,
        output_res_motion: false,
        jittered_motion: false,
    };
    let s = TemporalScaler::new(&dev, &desc).expect("temporal scaler");
    let tex = |f, (w, h), st| {
        dev.new_texture_2d(
            f,
            w,
            h,
            TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET,
            st,
        )
        .expect("texture")
    };
    let color = tex(PixelFormat::Bgra8Unorm, IN, StorageMode::Shared);
    let depth = tex(PixelFormat::Depth32Float, IN, StorageMode::Private);
    let motion = tex(PixelFormat::Rg16Float, IN, StorageMode::Shared);
    let out = tex(PixelFormat::Bgra8Unorm, OUT, StorageMode::Private);
    let shared_out = tex(PixelFormat::Bgra8Unorm, OUT, StorageMode::Shared);
    let frame = |output, content, jitter: (f32, f32)| TemporalFrame {
        color: &color,
        depth: &depth,
        motion: &motion,
        output,
        exposure: None,
        reactive: None,
        content,
        jitter,
        motion_scale: (1.0, 1.0),
        pre_exposure: 1.0,
        reset: false,
        depth_reversed: true,
    };
    assert!(s.check(&frame(&out, IN, (0.25, -0.25))).is_ok());
    assert!(
        s.check(&frame(&shared_out, IN, (0.0, 0.0))).is_err(),
        "shared output"
    );
    assert!(
        s.check(&frame(&out, (IN.0 / 2, IN.1), (0.0, 0.0))).is_err(),
        "content, not dynamic"
    );
    assert!(
        s.check(&frame(&out, (0, IN.1), (0.0, 0.0))).is_err(),
        "empty content"
    );
    assert!(
        s.check(&frame(&out, IN, (f32::NAN, 0.0))).is_err(),
        "NaN jitter"
    );
    assert!(
        s.check(&frame(&out, IN, (3.0, 0.0))).is_err(),
        "jitter out of range"
    );
}

/// Host-only: the format allowlists that stand before every MetalFX descriptor (review metalfx
/// MED-2; no GPU needed).
#[test]
fn only_allowlisted_formats_reach_metalfx() {
    for f in [
        PixelFormat::Bgra8Unorm,
        PixelFormat::Rgba16Float,
        PixelFormat::Rgb10a2Unorm,
    ] {
        assert!(color_format_ok(f), "{f:?}");
    }
    for f in [
        PixelFormat::R8Uint,
        PixelFormat::Rgba32Uint,
        PixelFormat::Bc1Rgba,
        PixelFormat::Depth32Float,
        PixelFormat::Rg16Float,
    ] {
        assert!(!color_format_ok(f), "{f:?}");
    }
    assert!(depth_format_ok(PixelFormat::Depth32Float) && depth_format_ok(PixelFormat::R32Float));
    assert!(!depth_format_ok(PixelFormat::Rgba8Unorm) && !depth_format_ok(PixelFormat::R32Uint));
    assert!(motion_format_ok(PixelFormat::Rg16Float) && !motion_format_ok(PixelFormat::Rg16Sint));
    assert!(!motion_format_ok(PixelFormat::Rgba16Float));
    assert!(reactive_format_ok(PixelFormat::R8Unorm) && !reactive_format_ok(PixelFormat::R8Uint));
}
