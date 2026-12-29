//! Translated D3D9 texture sampling (texld/texldp/texldb/texldl/texldd, sampler
//! swizzles, texkill), the half-pixel convention and SDL2's real D3D9 pixel shaders,
//! drawn on the Metal executor.
#![cfg(target_os = "macos")]

mod common;
mod sm_common;

use sm_common::draw::*;
use vmmate_d3d9::abi::PsVariant;
use vmmate_d3d9::sm;

const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];

fn f(c: [u8; 4]) -> [f32; 4] {
    c.map(|v| f32::from(v) / 255.0)
}

/// A 2x2 texture: red, green / blue, white.
fn quads() -> common::Tex {
    rgba_tex(0, 2, 2, &[RED, GREEN, BLUE, WHITE])
}

fn corners(c: &Case) {
    let img = c.run();
    check(img.px(2, 2), f(RED), 1);
    check(img.px(13, 2), f(GREEN), 1);
    check(img.px(2, 13), f(BLUE), 1);
    check(img.px(13, 13), f(WHITE), 1);
}

#[test]
fn texld_forms() {
    vmmate_gpulock::gpu_test_guard!();
    corners(&Case::ps("ps_2_0; dcl t0.xy; dcl_2d s0; texld r0, t0, s0; mov oC0, r0").tex(quads()));
    corners(
        &Case::ps("ps_3_0; dcl_texcoord0 v0.xy; dcl_2d s0; texld r0, v0, s0; mov oC0, r0")
            .tex(quads()),
    );
    // texldb (one mip: same texels), texldl, texldd
    corners(&Case::ps("ps_2_0; dcl t0; dcl_2d s0; texldb r0, t0, s0; mov oC0, r0").tex(quads()));
    corners(
        &Case::ps(
            "ps_3_0; dcl_texcoord0 v0; dcl_2d s0; def c0, 0, 0, 0, 0
             mov r1, v0; mov r1.w, c0.x; texldl r0, r1, s0; mov oC0, r0",
        )
        .tex(quads()),
    );
    corners(
        &Case::ps(
            "ps_2_x; dcl t0; dcl_2d s0; def c0, 0, 0, 0, 0
             texldd r0, t0, s0, c0, c0; mov oC0, r0",
        )
        .tex(quads()),
    );
    // texldp divides by w: coordinates 0..2 with w = 2
    let mut c = Case::ps("ps_2_0; dcl t0; dcl_2d s0; texldp r0, t0, s0; mov oC0, r0").tex(quads());
    c.tc0 = UV.map(|v| [v[0] * 2.0, v[1] * 2.0, 0.0, 2.0]);
    corners(&c);
    // undeclared sampler in a ps_2_0 shader falls back to 2D
    corners(&Case::ps("ps_2_0; dcl t0.xy; texld r0, t0, s0; mov oC0, r0").tex(quads()));
}

#[test]
fn sampler_swizzle_and_write_mask() {
    vmmate_gpulock::gpu_test_guard!();
    let c = Case::ps(
        "ps_2_x; dcl t0.xy; dcl_2d s0; def c0, 0.5, 0.5, 0.5, 0.5
         mov r0, c0; texld r0.xy, t0, s0.zxyw; mov oC0, r0",
    )
    .tex(quads());
    let img = c.run();
    // green texel (0, 1, 0) swizzled zxy -> (0, 0, 1); only xy written
    check(img.px(13, 2), [0.0, 0.0, 0.5, 0.5], 1);
    check(img.px(13, 13), [1.0, 1.0, 0.5, 0.5], 1);
}

#[test]
fn texkill_discards() {
    vmmate_gpulock::gpu_test_guard!();
    let c = Case::ps(
        "ps_2_0; dcl t0; def c0, -0.5, 0, 0, 0; def c1, 0, 1, 0, 1
         add r0, t0, c0; texkill r0; mov oC0, c1",
    );
    let img = c.run();
    check(img.px(2, 8), [0.0, 0.0, 0.0, 1.0], 0);
    check(img.px(13, 8), [0.0, 1.0, 0.0, 1.0], 0);
}

/// A 16x16 texture with one color per texel, drawn 1 texel per pixel with D3D9's usual
/// half-pixel-offset quad and linear filtering: every pixel must read its texel
/// exactly (a half-texel error would blend neighbours).
#[test]
fn half_pixel_convention_samples_texel_centres() {
    vmmate_gpulock::gpu_test_guard!();
    let n = 16u32;
    let texels: Vec<[u8; 4]> = (0..n * n)
        .map(|i| [(i % n * 16) as u8, (i / n * 16) as u8, 128, 255])
        .collect();
    let mut t = rgba_tex(0, n, n, &texels);
    t.filter = 0x15;
    let (vsb, _) = vs(
        "vs_2_0; dcl_position v0; dcl_texcoord0 v1; mov oPos, v0; mov oT0, v1",
        &Default::default(),
    );
    let (psb, _) = ps(
        "ps_2_0; dcl t0.xy; dcl_2d s0; texld r0, t0, s0; mov oC0, r0",
        &Default::default(),
    );
    let mut d = common::Draw::new(vsb, psb).quad(&[("TEXCOORD", 0, UV)]);
    // the app shifts its quad half a pixel up-left (D3D9 texel-to-pixel mapping)
    let mut v: Vec<f32> = d
        .vertices
        .chunks(4)
        .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    for vert in v.chunks_mut(8) {
        vert[0] -= 1.0 / n as f32;
        vert[1] += 1.0 / n as f32;
    }
    d.vertices = common::floats(&v);
    d.vs_cbs = vec![(
        2,
        common::floats(&[1.0 / n as f32, -1.0 / n as f32, 0.0, 0.0]),
    )];
    d.textures = vec![t];
    let (img, errors) = d.run();
    assert!(errors.is_empty(), "{errors:?}");
    for y in 0..n {
        for x in 0..n {
            let want = texels[(y * n + x) as usize];
            assert!(
                common::near(img.px(x, y), want, 1),
                "pixel ({x},{y}) {:?} want {want:?}",
                img.px(x, y)
            );
        }
    }
}

// SDL2 (zlib licence) src/render/direct3d/SDL_shaders_d3d.c: fxc /T ps_2_0 output.
const SDL_YUV_JPEG: &[u32] = &[
    0xffff0200, 0x0044fffe, 0x42415443, 0x0000001c, 0x000000d7, 0xffff0200, 0x00000003, 0x0000001c,
    0x00000100, 0x000000d0, 0x00000058, 0x00010003, 0x00000001, 0x00000070, 0x00000000, 0x00000080,
    0x00020003, 0x00000001, 0x00000098, 0x00000000, 0x000000a8, 0x00000003, 0x00000001, 0x000000c0,
    0x00000000, 0x53656874, 0x6c706d61, 0x742b7265, 0x65546568, 0x72757478, 0xab005565, 0x00070004,
    0x00040001, 0x00000001, 0x00000000, 0x53656874, 0x6c706d61, 0x742b7265, 0x65546568, 0x72757478,
    0xab005665, 0x00070004, 0x00040001, 0x00000001, 0x00000000, 0x53656874, 0x6c706d61, 0x742b7265,
    0x65546568, 0x72757478, 0xab005965, 0x00070004, 0x00040001, 0x00000001, 0x00000000, 0x325f7370,
    0x4d00305f, 0x6f726369, 0x74666f73, 0x29522820, 0x534c4820, 0x6853204c, 0x72656461, 0x6d6f4320,
    0x656c6970, 0x2e362072, 0x36392e33, 0x312e3030, 0x34383336, 0xababab00, 0x05000051, 0xa00f0000,
    0x00000000, 0xbf008081, 0xbf008081, 0x3f800000, 0x05000051, 0xa00f0001, 0x3f800000, 0x00000000,
    0x3fb374bc, 0x00000000, 0x05000051, 0xa00f0002, 0x3f800000, 0xbeb02de0, 0xbf36cf42, 0x00000000,
    0x05000051, 0xa00f0003, 0x3f800000, 0x3fe2d0e5, 0x00000000, 0x00000000, 0x0200001f, 0x80000000,
    0xb0030000, 0x0200001f, 0x80000000, 0x900f0000, 0x0200001f, 0x90000000, 0xa00f0800, 0x0200001f,
    0x90000000, 0xa00f0801, 0x0200001f, 0x90000000, 0xa00f0802, 0x03000042, 0x800f0000, 0xb0e40000,
    0xa0e40800, 0x03000042, 0x800f0001, 0xb0e40000, 0xa0e40801, 0x03000042, 0x800f0002, 0xb0e40000,
    0xa0e40802, 0x02000001, 0x80020000, 0x80000001, 0x02000001, 0x80040000, 0x80000002, 0x03000002,
    0x80070000, 0x80e40000, 0xa0e40000, 0x03000008, 0x80010001, 0x80e40000, 0xa0e40001, 0x03000008,
    0x80020001, 0x80e40000, 0xa0e40002, 0x0400005a, 0x80040001, 0x80e40000, 0xa0e40003, 0xa0aa0003,
    0x02000001, 0x80080001, 0xa0ff0000, 0x03000005, 0x800f0000, 0x80e40001, 0x90e40000, 0x02000001,
    0x800f0800, 0x80e40000, 0x0000ffff,
];

/// The BT601 / BT709 variants differ from JPEG only in the four def constants
/// (offset, R, G, B coefficient rows), at the same token offsets.
fn sdl_variant(offset: [u32; 4], r: [u32; 4], g: [u32; 4], b: [u32; 4]) -> Vec<u32> {
    let mut t = SDL_YUV_JPEG.to_vec();
    let base = 70; // first `def` token
    for (k, v) in [offset, r, g, b].iter().enumerate() {
        let at = base + 6 * k + 2;
        t[at..at + 4].copy_from_slice(v);
    }
    t
}

fn sdl_shaders() -> Vec<(&'static str, Vec<u32>)> {
    vec![
        ("jpeg", SDL_YUV_JPEG.to_vec()),
        (
            "bt601",
            sdl_variant(
                [0xbd808081, 0xbf008081, 0xbf008081, 0x3f800000],
                [0x3f950b0f, 0x00000000, 0x3fcc49ba, 0x00000000],
                [0x3f950b0f, 0xbec89a02, 0xbf5020c5, 0x00000000],
                [0x3f950b0f, 0x400119ce, 0x00000000, 0x00000000],
            ),
        ),
        (
            "bt709",
            sdl_variant(
                [0xbd808081, 0xbf008081, 0xbf008081, 0x3f800000],
                [0x3f950b0f, 0x00000000, 0x3fe57732, 0x00000000],
                [0x3f950b0f, 0xbe5a511a, 0xbf086c22, 0x00000000],
                [0x3f950b0f, 0x40073190, 0x00000000, 0x00000000],
            ),
        ),
    ]
}

#[test]
fn sdl2_yuv_shaders_translate() {
    vmmate_gpulock::gpu_test_guard!();
    assert_eq!(SDL_YUV_JPEG[70], 0x05000051);
    for (name, t) in sdl_shaders() {
        assert_eq!(
            sm::measure(|i| t.get(i).copied().unwrap_or(0), 4096),
            Some(t.len())
        );
        let p = sm::parse(&t).unwrap();
        let (_, info) = ps_tokens(&p, &PsVariant::default(), name);
        assert_eq!(info.float_constants, 0, "{name}: all constants are defs");
        assert_eq!(info.targets, 1);
        for s in 0..3 {
            assert_eq!(info.samplers[s], vmmate_d3d9::abi::SamplerDim::Tex2D);
        }
    }
}

#[test]
fn sdl2_yuv_jpeg_converts_a_known_texel() {
    vmmate_gpulock::gpu_test_guard!();
    let (y, u, v) = (153u8, 77u8, 179u8);
    let p = sm::parse(SDL_YUV_JPEG).unwrap();
    let (psb, _) = ps_tokens(&p, &PsVariant::default(), "jpeg");
    let (vsb, _) = vs(PASS_VS, &Default::default());
    let mut d = common::Draw::new(vsb, psb).quad(&[
        ("TEXCOORD", 0, UV),
        ("TEXCOORD", 1, [[0.0; 4]; 4]),
        ("COLOR", 0, [[1.0; 4]; 4]),
        ("COLOR", 1, [[0.0; 4]; 4]),
    ]);
    d.vs_cbs = vec![(2, common::floats(&[1.0 / 16.0, -1.0 / 16.0, 0.0, 0.0]))];
    d.textures = (0..3)
        .map(|k| rgba_tex(k, 1, 1, &[[[y, u, v][k as usize], 0, 0, 255]]))
        .collect();
    let (img, errors) = d.run();
    assert!(errors.is_empty(), "{errors:?}");
    let yuv = [y, u, v].map(|c| f32::from(c) / 255.0);
    let (yy, uu, vv) = (yuv[0], yuv[1] - 0.501_960_8, yuv[2] - 0.501_960_8);
    let want = [
        yy + 1.402 * vv,
        yy - 0.3441 * uu - 0.7141 * vv,
        yy + 1.772 * uu,
        1.0,
    ];
    check(img.px(8, 8), want, 1);
}

#[test]
fn missing_channels_read_one() {
    vmmate_gpulock::gpu_test_guard!();
    // D3D9 samples R32F as (r, 1, 1, 1) and G16R16F as (r, g, 1, 1) (PsVariant.fill)
    let tex = |format: u32, texel: Vec<u8>| common::Tex {
        slot: 0,
        format,
        // two 4-byte texels: the upload pitch must be a multiple of 8 bytes
        width: 2,
        height: 1,
        pixels: [texel.clone(), texel].concat(),
        filter: 0,
        address: 3,
    };
    let r32 = 0.5f32.to_le_bytes().to_vec();
    // R16G16_FLOAT (0.25, 0.75)
    let rg16 = [0x3400u16, 0x3a00]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect::<Vec<u8>>();
    for (format, texel, fill, want) in [
        (41, r32, 0b11u32, [0.5, 1.0, 1.0, 1.0]),
        (34, rg16.clone(), 0b01, [0.25, 0.75, 1.0, 1.0]),
        (34, rg16, 0, [0.25, 0.75, 0.0, 1.0]),
    ] {
        let mut c = Case::ps("ps_2_0; dcl t0.xy; dcl_2d s0; texld r0, t0, s0; mov oC0, r0")
            .tex(tex(format, texel));
        c.psv = PsVariant {
            fill,
            ..Default::default()
        };
        let img = c.run();
        check(img.px(8, 8), want, 1);
    }
}

#[test]
fn missing_channels_read_one_on_high_samplers() {
    vmmate_gpulock::gpu_test_guard!();
    // the fill covers s8..s15 too (PsVariant.fill: two bits per sampler 0..15)
    let texel = 0.5f32.to_le_bytes().to_vec();
    let tex = common::Tex {
        slot: 9,
        format: 41, // R32_FLOAT
        width: 2,
        height: 1,
        pixels: [texel.clone(), texel].concat(),
        filter: 0,
        address: 3,
    };
    let mut c = Case::ps("ps_2_0; dcl t0.xy; dcl_2d s9; texld r0, t0, s9; mov oC0, r0").tex(tex);
    c.psv = PsVariant {
        fill: 0b11 << 18,
        ..Default::default()
    };
    let img = c.run();
    check(img.px(8, 8), [0.5, 1.0, 1.0, 1.0], 1);
}
