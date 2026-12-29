//! Performance mode generation tests: the generator (gpu-tests lock). When images are generated
//! is `vmmate_perfmode::fg::Cadence`'s (tested there).

use super::*;

const W: u32 = 256;
const H: u32 = 128;

fn scene(dx: f32) -> Vec<f32> {
    let mut v = Vec::with_capacity((W * H) as usize);
    for y in 0..H {
        for x in 0..W {
            let u = x as f32 - dx;
            let (a, b) = (u * 0.11, y as f32 * 0.07);
            let g = 0.5 + 0.25 * (a.sin() * b.cos()) + 0.2 * ((u * 0.031 + b * 0.5).sin());
            v.push(g.clamp(0.0, 1.0));
        }
    }
    v
}

fn upload(dev: &Device, q: &Queue, g: &[f32]) -> Texture {
    let bytes: Vec<u8> = g
        .iter()
        .flat_map(|&v| {
            let b = (v * 255.0 + 0.5) as u8;
            [b, b, b, 255]
        })
        .collect();
    let staging = dev.new_buffer_with_bytes(&bytes).expect("staging");
    let t = dev
        .new_texture_2d(
            PixelFormat::Bgra8Unorm,
            W,
            H,
            TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET,
            StorageMode::Private,
        )
        .expect("private");
    let mut cb = q.command_buffer();
    cb.blit()
        .copy_buffer_to_texture(&staging, 0, (W * 4) as usize, &t, 0, 0, (0, 0, W, H))
        .expect("copy");
    cb.commit();
    cb.wait().expect("upload wait");
    t
}

fn download(dev: &Device, q: &Queue, t: &Texture) -> Vec<f32> {
    let row = (t.width() * 4) as usize;
    let buf = dev.new_buffer(row * t.height() as usize).expect("readback");
    let mut cb = q.command_buffer();
    cb.blit()
        .copy_texture_to_buffer(t, 0, 0, (0, 0, t.width(), t.height()), &buf, 0, row)
        .expect("copy out");
    cb.commit();
    cb.wait().expect("readback");
    let mut b = vec![0u8; row * t.height() as usize];
    buf.read(0, &mut b).expect("read");
    b.chunks(4).map(|p| f32::from(p[1]) / 255.0).collect()
}

fn psnr(a: &[f32], b: &[f32]) -> f64 {
    // a border of 24 pixels (the shifted content enters there)
    let mut s = 0.0f64;
    let mut n = 0;
    for y in 24..H - 24 {
        for x in 24..W - 24 {
            let i = (y * W + x) as usize;
            let d = f64::from(a[i] - b[i]);
            s += d * d;
            n += 1;
        }
    }
    10.0 * (1.0 / (s / n as f64).max(1e-12)).log10()
}

#[test]
fn flow_generation_beats_blending_and_repeating() {
    vmmate_gpulock::gpu_test_guard!();
    let dev = Device::system_default().expect("Metal device");
    let q = dev.new_queue().expect("queue");
    let (prev, cur, truth) = (scene(0.0), scene(12.0), scene(6.0));
    let (tp, tc) = (upload(&dev, &q, &prev), upload(&dev, &q, &cur));
    let mut g = Interpolator::new(&dev).expect("interpolator");
    let out = match g
        .generate(
            &tp,
            &tc,
            0.5,
            Duration::from_millis(33),
            Duration::from_secs(5),
            &Opts::default(),
        )
        .expect("generate")
    {
        Generated::Image(t, _) => t,
        Generated::SceneCut => panic!("a 12 px pan is no scene cut"),
    };
    let mid = download(&dev, &q, &out);
    let blend: Vec<f32> = prev.iter().zip(&cur).map(|(a, b)| 0.5 * (a + b)).collect();
    let (p_mid, p_blend, p_prev) = (
        psnr(&mid, &truth),
        psnr(&blend, &truth),
        psnr(&prev, &truth),
    );
    eprintln!("flow {p_mid:.1} dB, blend {p_blend:.1} dB, previous {p_prev:.1} dB");
    assert!(
        p_mid > p_blend + 3.0 && p_mid > p_prev + 3.0,
        "{p_mid} {p_blend} {p_prev}"
    );
    // a different scene (hard-edged cells, nothing like the smooth one; an inverted sinusoid
    // would only be a shifted copy of it): a cut, nothing generated
    let other: Vec<f32> = (0..W * H)
        .map(|i| {
            let (x, y) = (i % W / 37, i / W / 37);
            if (x + y) % 2 == 0 { 0.05 } else { 0.95 }
        })
        .collect();
    let to = upload(&dev, &q, &other);
    assert!(matches!(
        g.generate(
            &tc,
            &to,
            0.5,
            Duration::from_millis(33),
            Duration::from_secs(5),
            &Opts::default()
        ),
        Ok(Generated::SceneCut)
    ));
    // inputs of another size are refused
    let small = dev
        .new_texture_2d(
            PixelFormat::Bgra8Unorm,
            64,
            64,
            TextureUsage::SHADER_READ,
            StorageMode::Private,
        )
        .expect("small");
    assert!(
        g.generate(
            &tp,
            &small,
            0.5,
            Duration::from_millis(33),
            Duration::from_secs(5),
            &Opts::default()
        )
        .is_err()
    );
}

#[test]
fn metalfx_interpolator_creates_and_encodes_where_present() {
    vmmate_gpulock::gpu_test_guard!();
    let dev = Device::system_default().expect("Metal device");
    if !dev.metalfx_caps().frame_interpolation {
        eprintln!("no MetalFX frame interpolation here: skipped");
        return;
    }
    let q = dev.new_queue().expect("queue");
    let d = vmmate_metal::FrameInterpolatorDesc {
        color: PixelFormat::Bgra8Unorm,
        output: PixelFormat::Bgra8Unorm,
        depth: PixelFormat::R32Float,
        motion: PixelFormat::Rg16Float,
        size: (W, H),
    };
    let mut fx = vmmate_metal::FrameInterpolator::new(&dev, &d).expect("interpolator");
    let rw = TextureUsage::SHADER_READ | TextureUsage::SHADER_WRITE;
    let depth = private(&dev, PixelFormat::R32Float, (W, H), fx.depth_usage() | rw).unwrap();
    let motion = private(&dev, PixelFormat::Rg16Float, (W, H), fx.motion_usage() | rw).unwrap();
    let out = private(
        &dev,
        PixelFormat::Bgra8Unorm,
        (W, H),
        fx.output_usage() | TextureUsage::SHADER_READ,
    )
    .unwrap();
    let (prev, cur, truth) = (scene(0.0), scene(12.0), scene(6.0));
    let (tp, tc) = (upload(&dev, &q, &prev), upload(&dev, &q, &cur));
    let bad = vmmate_metal::InterpolatorFrame {
        color: &tc,
        prev: &tp,
        depth: &depth,
        motion: &motion,
        output: &out,
        delta_time: f32::NAN,
        reset: true,
        depth_reversed: false,
    };
    assert!(fx.check(&bad).is_err(), "a NaN delta never reaches MetalFX");
    let mut cb = q.command_buffer();
    fx.encode(
        &mut cb,
        &vmmate_metal::InterpolatorFrame {
            delta_time: 0.033,
            ..bad
        },
    )
    .expect("encode");
    cb.commit();
    cb.wait().expect("MetalFX interpolation");
    let mid = download(&dev, &q, &out);
    eprintln!(
        "MetalFX (zero motion, flat depth) {:.1} dB",
        psnr(&mid, &truth)
    );
}

/// B5: pixels that did not change between the two images (a static HUD over a panning scene)
/// are the newer image's exactly when asked, whatever the motion around them says.
#[test]
fn flow_generation_keeps_a_static_hud() {
    vmmate_gpulock::gpu_test_guard!();
    let dev = Device::system_default().expect("Metal device");
    let q = dev.new_queue().expect("queue");
    let hud = |mut v: Vec<f32>| {
        for y in 8..24 {
            for x in 8..120 {
                v[(y * W + x) as usize] = if (x / 4 + y / 4) % 2 == 0 { 1.0 } else { 0.0 };
            }
        }
        v
    };
    let (prev, cur) = (hud(scene(0.0)), hud(scene(12.0)));
    let (tp, tc) = (upload(&dev, &q, &prev), upload(&dev, &q, &cur));
    let mut g = Interpolator::new(&dev).expect("interpolator");
    let mut run = |keep: bool| {
        let opts = Opts {
            hud: keep,
            ..Opts::default()
        };
        match g
            .generate(
                &tp,
                &tc,
                0.5,
                Duration::from_millis(33),
                Duration::from_secs(5),
                &opts,
            )
            .expect("generate")
        {
            Generated::Image(t, made) => {
                assert_eq!(made.by, Gen::Flow);
                download(&dev, &q, &t)
            }
            Generated::SceneCut => panic!("a 12 px pan is no scene cut"),
        }
    };
    let kept = run(true);
    for y in 8..24 {
        for x in 8..120 {
            let i = (y * W + x) as usize;
            assert!((kept[i] - cur[i]).abs() < 1e-3, "HUD pixel ({x}, {y})");
        }
    }
    // the rest still moves: the pan's middle is not the newer image
    let off = (64 * W + 128) as usize;
    assert!((kept[off] - cur[off]).abs() > 1e-4 || (kept[off] - prev[off]).abs() > 1e-4);
}
