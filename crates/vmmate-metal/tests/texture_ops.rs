//! Translated texture instructions on the GPU with exact expected values: loads (with
//! offsets, mips, slices and D3D's zero-for-out-of-range), every sampling variant,
//! comparison, gather (including programmable offsets beyond Metal's [-8, 7]), resinfo
//! and lod. Shaders: crates/vmmate-dxbc/tests/shaders/tex.rs.
#![cfg(target_os = "macos")]

#[path = "../../vmmate-dxbc/tests/shaders/mod.rs"]
mod shaders;
mod support;

use shaders::tex;
use support::raw::{self, Bindings, SamplerDesc, Tex, fmt, ty};
use support::*;
use vmmate_dxbc::msl::CBUFFER_SLOT_BASE;
use vmmate_metal::*;

const CB0: usize = CBUFFER_SLOT_BASE as usize;

fn f4(v: &[[f32; 4]]) -> Vec<u8> {
    v.iter().flatten().flat_map(|f| f.to_le_bytes()).collect()
}

/// Fill mip `level` / `slice` of a w x h RGBA32Float texture with f(x, y).
fn fill(
    t: &Tex,
    level: usize,
    slice: usize,
    w: usize,
    h: usize,
    f: impl Fn(usize, usize) -> [f32; 4],
) {
    let mut v = Vec::new();
    for y in 0..h {
        for x in 0..w {
            v.push(f(x, y));
        }
    }
    t.upload(level, slice, [0, 0, 0, w, h, 1], &f4(&v));
}

fn point(dev: &Device) -> raw::Obj {
    raw::sampler(
        dev,
        &SamplerDesc {
            linear: false,
            mip: 1,
            address: 0,
            compare: None,
        },
    )
}

fn bind<'a>(t: &Tex, s: Option<&raw::Obj>, cb: &[[f32; 4]]) -> Bindings<'a> {
    Bindings {
        textures: vec![(0, t.obj.0)],
        samplers: s.map(|s| vec![(0, s.0)]).unwrap_or_default(),
        buffers: vec![],
        bytes: vec![(CB0, f4(cb))],
    }
}

fn i(v: i32) -> f32 {
    f32::from_bits(v as u32)
}

/// The ld tests run with the bounds read per load, with `MslOpt::SPECLOAD` (sizes read once)
/// and with `MslOpt::HWLD` (unguarded reads: the GPU gives D3D's out-of-range value; vmmate-gpu
/// turns it on only where its self-test proves that, which these tests assume of this Mac).
fn ld_opts() -> [vmmate_dxbc::msl::Options; 3] {
    use vmmate_dxbc::msl::MslOpt;
    [0, MslOpt::SPECLOAD, MslOpt::SPECLOAD | MslOpt::HWLD].map(|bits| vmmate_dxbc::msl::Options {
        msl: MslOpt(bits),
        ..Default::default()
    })
}

/// B1: an out-of-range ld returns 0 in the format's components and the format's
/// default in missing ones, so alpha reads 1 for R8 and R32F and 0 for RGBA8, on the guarded
/// paths (clamp_to_zero alpha default) and the HWLD path alike; in range a format without
/// alpha reads alpha 1.
#[test]
fn ld_out_of_range_gives_the_formats_alpha_default() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    for (format, alpha_missing) in [
        (fmt::R8_UNORM, true),
        (fmt::R32_FLOAT, true),
        (fmt::RGBA8_UNORM, false),
    ] {
        let t = raw::texture(&dev, ty::T2D, format, (4, 4, 1), 1, 1, 1);
        let bpp = raw::bytes_per_pixel(format);
        t.upload(0, 0, [0, 0, 0, 4, 4, 1], &vec![0x40; 16 * bpp]);
        for opts in ld_opts() {
            let px = render_raw_with(
                &dev,
                &tex::ld_2d(),
                (6, 6),
                &bind(&t, None, &[[i(0), 0.0, 0.0, 0.0], [0.0; 4]]),
                opts,
            );
            for py in 0..6 {
                for qx in 0..6 {
                    let a = px[py * 6 + qx][3];
                    let inside = qx + 1 < 4 && py < 4;
                    let want = match (inside, alpha_missing) {
                        (_, true) => 1.0,
                        (true, false) => f32::from(0x40u8) / 255.0,
                        (false, false) => 0.0,
                    };
                    assert!(
                        (a - want).abs() < 1e-6,
                        "format {format} pixel {qx},{py} alpha {a} {opts:?}"
                    );
                    if !inside {
                        assert_eq!(
                            &px[py * 6 + qx][..3],
                            &[0.0; 3],
                            "format {format} {qx},{py} {opts:?}"
                        );
                    }
                }
            }
        }
    }
}

/// B1 on a typed buffer: past its end an R32_UINT view reads (0, 0, 0, 1) with HWLD (the
/// guarded form cannot know the view's format and reads all zero). The shader's uint texels
/// come out as floats of their values.
#[test]
fn ld_typed_buffer_out_of_range_alpha_default_with_hwld() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let buf = dev.new_buffer_with_bytes(&words(&[7; 3])).unwrap();
    let t = raw::texture_buffer(&buf, fmt::R32_UINT, 0, 3, 1);
    let px = render_raw_with(
        &dev,
        &tex::ld_buffer(),
        (4, 1),
        &bind(&t, None, &[[0.0; 4], [0.0; 4]]),
        ld_opts()[2],
    );
    assert_eq!(
        px,
        [
            [7.0, 0.0, 0.0, 1.0],
            [7.0, 0.0, 0.0, 1.0],
            [7.0, 0.0, 0.0, 1.0],
            [0.0, 0.0, 0.0, 1.0]
        ]
    );
}

#[test]
fn ld_with_offset_mips_and_out_of_range_zero() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let t = raw::texture(&dev, ty::T2D, fmt::RGBA32_FLOAT, (4, 4, 1), 2, 1, 1);
    fill(&t, 0, 0, 4, 4, |x, y| [x as f32, y as f32, 0.0, 1.0]);
    fill(&t, 1, 0, 2, 2, |x, y| [x as f32, y as f32, 1.0, 1.0]);
    for ((mip, size), opts) in [(0, 4), (1, 2), (2, 0)]
        .into_iter()
        .flat_map(|m| ld_opts().map(|o| (m, o)))
    {
        let px = render_raw_with(
            &dev,
            &tex::ld_2d(),
            (6, 6),
            &bind(&t, None, &[[i(mip), 0.0, 0.0, 0.0], [0.0; 4]]),
            opts,
        );
        for py in 0..6 {
            for qx in 0..6 {
                // aoffimmi(1, 0): reads texel (x + 1, y)
                let want = if qx + 1 < size && py < size {
                    [(qx + 1) as f32, py as f32, mip as f32, 1.0]
                } else {
                    [0.0; 4]
                };
                assert_eq!(px[py * 6 + qx], want, "mip {mip} pixel {qx},{py} {opts:?}");
            }
        }
    }
}

#[test]
fn ld_from_array_slices_with_resource_swizzle() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let t = raw::texture(&dev, ty::T2D_ARRAY, fmt::RGBA32_FLOAT, (2, 2, 1), 1, 3, 1);
    for s in 0..3 {
        fill(&t, 0, s, 2, 2, |x, y| [x as f32, y as f32, s as f32, 7.0]);
    }
    for (slice, opts) in [0, 2, 3]
        .into_iter()
        .flat_map(|s| ld_opts().map(|o| (s, o)))
    {
        let px = render_raw_with(
            &dev,
            &tex::ld_2d_array(),
            (3, 3),
            &bind(&t, None, &[[0.0, i(slice), 0.0, 0.0], [0.0; 4]]),
            opts,
        );
        for py in 0..3 {
            for qx in 0..3 {
                let want = if qx < 2 && py < 2 && slice < 3 {
                    [7.0, slice as f32, py as f32, qx as f32] // .wzyx
                } else {
                    [0.0; 4]
                };
                assert_eq!(
                    px[py * 3 + qx],
                    want,
                    "slice {slice} pixel {qx},{py} {opts:?}"
                );
            }
        }
    }
}

#[test]
fn texture1d_is_a_height_one_2d_texture() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    // backend obligation: D3D Texture1D -> MTLTextureType2D, height 1
    let t = raw::texture(&dev, ty::T2D, fmt::RGBA32_FLOAT, (4, 1, 1), 3, 1, 1);
    for (level, w) in [(0, 4), (1, 2), (2, 1)] {
        fill(&t, level, 0, w, 1, |x, _| {
            [x as f32, level as f32, 0.0, 1.0]
        });
    }
    for opts in ld_opts() {
        let px = render_raw_with(
            &dev,
            &tex::ld_1d(),
            (5, 1),
            &bind(&t, None, &[[i(1), 0.0, 0.0, 0.0], [0.0; 4]]),
            opts,
        );
        assert_eq!(
            px,
            [
                [0.0, 1.0, 0.0, 1.0],
                [1.0, 1.0, 0.0, 1.0],
                [0.0; 4],
                [0.0; 4],
                [0.0; 4]
            ],
            "{opts:?}"
        );
    }
    let s = point(&dev);
    // u = 0.6 -> texel 2 of 4 at mip 0, texel 1 of 2 at mip 1
    for (lod, want) in [
        (0.0, [2.0, 0.0, 0.0, 1.0]),
        (1.0, [1.0, 1.0, 0.0, 1.0]),
        (7.0, [0.0, 2.0, 0.0, 1.0]),
    ] {
        let px = render_raw(
            &dev,
            &tex::sample_1d(),
            (1, 1),
            &bind(&t, Some(&s), &[[0.6, 0.0, lod, 0.0], [0.0; 4]]),
        );
        assert_eq!(px[0], want, "lod {lod}");
    }
}

#[test]
fn ld_typed_buffer_is_bounds_checked() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let data: Vec<u32> = (0..3).flat_map(|e| [e, 10 + e, 20 + e, 30 + e]).collect();
    let buf = dev.new_buffer_with_bytes(&words(&data)).unwrap();
    let t = raw::texture_buffer(&buf, fmt::RGBA32_UINT, 0, 3, 1);
    for opts in ld_opts() {
        let px = render_raw_with(
            &dev,
            &tex::ld_buffer(),
            (4, 1),
            &bind(&t, None, &[[0.0; 4], [0.0; 4]]),
            opts,
        );
        assert_eq!(
            px,
            [
                [0.0, 10.0, 20.0, 30.0],
                [1.0, 11.0, 21.0, 31.0],
                [2.0, 12.0, 22.0, 32.0],
                [0.0; 4]
            ],
            "{opts:?}"
        );
    }
}

fn mip_texture(dev: &Device) -> Tex {
    let t = raw::texture(dev, ty::T2D, fmt::RGBA32_FLOAT, (4, 4, 1), 3, 1, 1);
    for (level, w) in [(0, 4), (1, 2), (2, 1)] {
        fill(&t, level, 0, w, w, |_, _| {
            [level as f32, 10.0 * level as f32, 0.0, 1.0]
        });
    }
    t
}

#[test]
fn sample_lod_bias_and_gradients_select_mips() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let t = mip_texture(&dev);
    let s = point(&dev);
    let level = |l: f32| [l, 10.0 * l, 0.0, 1.0];
    // 4x4 target over a 4x4 texture: implicit lod 0
    let cases: [(&str, f32, [f32; 4]); 9] = [
        ("sample", 0.0, level(0.0)),
        ("sample_l", 1.0, level(1.0)),
        ("sample_l", 1.4, level(1.0)),
        ("sample_l", 9.0, level(2.0)),
        ("sample_b", 1.0, level(1.0)),
        ("sample_b", 2.0, level(2.0)),
        ("sample_d", 0.25, level(0.0)), // 1 texel per pixel
        ("sample_d", 0.5, level(1.0)),  // 2 texels
        ("sample_d", 1.0, level(2.0)),  // 4 texels
    ];
    for (op, z, want) in cases {
        let px = render_raw(
            &dev,
            &tex::sample_2d(op),
            (4, 4),
            &bind(&t, Some(&s), &[[0.25, 0.25, z, 0.0], [0.0; 4]]),
        );
        assert!(px.iter().all(|p| *p == want), "{op} {z}: {px:?}");
    }
}

#[test]
fn array_slice_is_rounded_and_clamped() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let t = raw::texture(&dev, ty::T2D_ARRAY, fmt::RGBA32_FLOAT, (1, 1, 1), 1, 3, 1);
    for s in 0..3 {
        fill(&t, 0, s, 1, 1, |_, _| {
            [10.0 * (s + 1) as f32, 0.0, 0.0, 1.0]
        });
    }
    let smp = point(&dev);
    for (slice, want) in [
        (0.0, 10.0),
        (1.2, 20.0),
        (1.6, 30.0),
        (9.0, 30.0),
        (-3.0, 10.0),
    ] {
        let px = render_raw(
            &dev,
            &tex::sample_2d_array(),
            (1, 1),
            &bind(&t, Some(&smp), &[[0.5, 0.5, slice, 0.0], [0.0; 4]]),
        );
        assert_eq!(px[0][0], want, "slice {slice}");
    }
}

#[test]
fn cube_faces_follow_d3d_order() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let t = raw::texture(&dev, ty::CUBE, fmt::RGBA32_FLOAT, (1, 1, 1), 1, 1, 1);
    for face in 0..6 {
        fill(&t, 0, face, 1, 1, |_, _| [face as f32, 0.0, 0.0, 1.0]);
    }
    let s = point(&dev);
    let dirs = [
        [1.0, 0.0, 0.0],
        [-1.0, 0.0, 0.0],
        [0.0, 1.0, 0.0],
        [0.0, -1.0, 0.0],
        [0.0, 0.0, 1.0],
        [0.0, 0.0, -1.0],
    ];
    for (face, d) in dirs.iter().enumerate() {
        let px = render_raw(
            &dev,
            &tex::sample_cube(),
            (1, 1),
            &bind(&t, Some(&s), &[[d[0], d[1], d[2], 0.0], [0.0; 4]]),
        );
        assert_eq!(px[0], [face as f32, 0.0, 0.0, 1.0], "direction {d:?}");
    }
}

fn depth_texture(dev: &Device) -> Tex {
    let t = raw::texture(dev, ty::T2D, fmt::DEPTH32_FLOAT, (2, 2, 1), 1, 1, 1);
    t.upload(0, 0, [0, 0, 0, 2, 2, 1], &floats(&[0.25, 0.5, 0.75, 1.0]));
    t
}

fn less(dev: &Device) -> raw::Obj {
    // MTLCompareFunctionLess = 1: passes when reference < texel (D3D's LESS)
    raw::sampler(
        dev,
        &SamplerDesc {
            linear: false,
            mip: 0,
            address: 0,
            compare: Some(1),
        },
    )
}

#[test]
fn comparison_sampling_on_depth_textures() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let t = depth_texture(&dev);
    let s = less(&dev);
    for lz in [false, true] {
        let px = render_raw(
            &dev,
            &tex::sample_c(lz),
            (2, 2),
            &bind(&t, Some(&s), &[[0.5, 0.5, 0.6, 0.0], [0.0; 4]]),
        );
        assert_eq!(px, [[0.0; 4], [0.0; 4], [1.0; 4], [1.0; 4]], "lz {lz}");
    }
    // gather4_c at the center: (x, y, z, w) = texels (0,1), (1,1), (1,0), (0,0)
    let px = render_raw(
        &dev,
        &tex::gather_c(),
        (1, 1),
        &bind(&t, Some(&s), &[[0.5, 0.5, 0.6, 0.0], [0.0; 4]]),
    );
    assert_eq!(px[0], [1.0, 1.0, 0.0, 0.0]);
}

#[test]
fn gather_order_channel_and_large_programmable_offsets() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let s = point(&dev);
    let t = raw::texture(&dev, ty::T2D, fmt::RGBA32_FLOAT, (4, 4, 1), 1, 1, 1);
    fill(&t, 0, 0, 4, 4, |x, y| {
        [100.0, (x + 10 * y) as f32, 0.0, 0.0]
    });
    // corner between texels 1 and 2 in both axes; D3D order: (0,1) (1,1) (1,0) (0,0)
    let px = render_raw(
        &dev,
        &tex::gather("y"),
        (1, 1),
        &bind(&t, Some(&s), &[[0.5, 0.5, 0.0, 0.0], [0.0; 4]]),
    );
    assert_eq!(px[0], [21.0, 22.0, 12.0, 11.0]);
    let t = raw::texture(&dev, ty::T2D, fmt::RGBA32_FLOAT, (16, 16, 1), 1, 1, 1);
    fill(&t, 0, 0, 16, 16, |x, y| {
        [(x + 100 * y) as f32, 0.0, 0.0, 0.0]
    });
    // offset (9, 1) is outside Metal's immediate range [-8, 7]
    let px = render_raw(
        &dev,
        &tex::gather_po(),
        (1, 1),
        &bind(
            &t,
            Some(&s),
            &[[2.0 / 16.0, 2.0 / 16.0, 0.0, 0.0], [i(9), i(1), 0.0, 0.0]],
        ),
    );
    assert_eq!(px[0], [310.0, 311.0, 211.0, 210.0]);
    // only the low 6 bits count: 64 + 9 = 9, -64 + 1 = 1
    let px = render_raw(
        &dev,
        &tex::gather_po(),
        (1, 1),
        &bind(
            &t,
            Some(&s),
            &[
                [2.0 / 16.0, 2.0 / 16.0, 0.0, 0.0],
                [i(73), i(-63), 0.0, 0.0],
            ],
        ),
    );
    assert_eq!(px[0], [310.0, 311.0, 211.0, 210.0]);
}

#[test]
fn resinfo_return_types_and_out_of_range_mip() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let t = raw::texture(&dev, ty::T2D_ARRAY, fmt::RGBA32_FLOAT, (8, 4, 1), 3, 3, 1);
    let run = |ret: u32, mip: i32| {
        render_raw(
            &dev,
            &tex::resinfo(ret),
            (1, 1),
            &bind(&t, None, &[[i(mip), 0.0, 0.0, 0.0], [0.0; 4]]),
        )[0]
    };
    assert_eq!(run(0, 1), [4.0, 2.0, 3.0, 3.0]);
    assert_eq!(run(2, 1), [4.0, 2.0, 3.0, 3.0]);
    assert_eq!(run(2, 0), [8.0, 4.0, 3.0, 3.0]);
    assert_eq!(run(1, 1), [0.25, 0.5, 1.0 / 3.0, 3.0]);
    assert_eq!(run(0, 7), [0.0, 0.0, 0.0, 3.0]);
}

#[test]
fn lod_query_reports_clamped_and_unclamped() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let s = raw::sampler(
        &dev,
        &SamplerDesc {
            linear: true,
            mip: 2,
            address: 0,
            compare: None,
        },
    );
    // 32x32 with 2 mips sampled at 4 texels per pixel: lod 2, clamped to 1
    let t = raw::texture(&dev, ty::T2D, fmt::RGBA32_FLOAT, (32, 32, 1), 2, 1, 1);
    let px = render_raw(
        &dev,
        &tex::lod(),
        (8, 8),
        &bind(&t, Some(&s), &[[0.125, 0.125, 0.0, 0.0], [0.0; 4]]),
    );
    assert!(px.iter().all(|p| *p == [1.0, 2.0, 0.0, 0.0]), "{:?}", px[0]);
}
