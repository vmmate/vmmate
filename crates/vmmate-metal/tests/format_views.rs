//! Views that keep a texture's layout need no `MTLTextureUsagePixelFormatView` (U1 of
//! GFX): a swizzled view (D3D's X8 formats read alpha as 1) and an sRGB view of a
//! UNORM texture (or the reverse) are made from textures created without the usage, so the
//! texture keeps Apple GPUs' lossless compression. Also the packed 16-bit formats D3D9
//! uploads as they are (R5G6B5, A1R5G5B5, A4R4G4B4 through a swizzle) and its 8-bit
//! luminance/alpha formats as R8/RG8/A8 with swizzles. Each test reads the texels back
//! through a compute kernel; `views_pass_metal_validation` reruns them under Metal API
//! validation, which asserts on a view the texture's usage does not allow.
#![cfg(target_os = "macos")]

#[path = "../../vmmate-dxbc/tests/shaders/mod.rs"]
mod shaders;
mod support;

use support::raw::{self, Bindings};
use support::*;
use vmmate_metal::{
    Device, NO_SWIZZLE, PixelFormat, Pool, StorageMode, Swizzle, Swizzles, Texture, TextureType,
    TextureUsage,
};

const READ4: &str = r"
#include <metal_stdlib>
using namespace metal;
kernel void read4(texture2d<float, access::read> t [[texture(0)]],
                  device float4 *o [[buffer(0)]],
                  uint i [[thread_position_in_grid]]) {
    o[i] = t.read(uint2(i, 0));
}
";

/// Texels 0..4 of row 0 of `view`, as a shader reads them.
fn read4(dev: &Device, view: &Texture) -> [[f32; 4]; 4] {
    let f = dev
        .compile(READ4)
        .and_then(|l| l.function("read4"))
        .unwrap();
    let p = raw::compute_pipeline(dev, &f);
    let out = dev.new_buffer(64).unwrap();
    let b = Bindings {
        textures: vec![(0, view.raw())],
        buffers: vec![(0, &out)],
        ..Default::default()
    };
    let q = dev.new_queue().unwrap();
    raw::dispatch(q.raw(), &p, &b, [1, 1, 1], [4, 1, 1]);
    let mut bytes = [0u8; 64];
    out.read(0, &mut bytes).unwrap();
    std::array::from_fn(|t| {
        std::array::from_fn(|c| {
            let o = (t * 4 + c) * 4;
            f32::from_le_bytes(bytes[o..o + 4].try_into().unwrap())
        })
    })
}

/// A 4x1 texture of `format` without pixel-format-view usage, holding `texels`.
fn texture(dev: &Device, format: PixelFormat, texels: &[u8]) -> Texture {
    let usage = if format.is_renderable() {
        TextureUsage(TextureUsage::SHADER_READ.0 | TextureUsage::RENDER_TARGET.0)
    } else {
        TextureUsage::SHADER_READ
    };
    let t = dev
        .new_texture_2d(format, 4, 1, usage, StorageMode::Shared)
        .unwrap();
    assert!(!t.usage().contains(TextureUsage::PIXEL_FORMAT_VIEW));
    t.upload((0, 0, 4, 1), texels, texels.len()).unwrap();
    t
}

fn view(t: &Texture, format: PixelFormat, swizzle: Swizzles) -> Texture {
    t.view_swizzled(format, TextureType::D2, 0..1, 0..1, swizzle)
        .unwrap_or_else(|e| panic!("{e}"))
}

fn assert_near(got: [[f32; 4]; 4], want: [[f32; 4]; 4], what: &str) {
    for (g, w) in got.iter().flatten().zip(want.iter().flatten()) {
        assert!(
            (g - w).abs() <= 0.5 / 255.0,
            "{what}: got {got:?}, want {want:?}"
        );
    }
}

fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

#[test]
fn x8_swizzle_and_srgb_views_need_no_pixel_format_view() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    use Swizzle::*;
    let rgb1 = [Red, Green, Blue, One];
    // BGRA bytes, alpha not 1 (what an X8 texture may hold in its unused byte)
    let texels = [
        0x00, 0x00, 0xff, 0x00, //
        0x00, 0xff, 0x00, 0x10, //
        0xff, 0x00, 0x00, 0x80, //
        0x80, 0x80, 0x80, 0x00,
    ];
    let t = texture(&dev, PixelFormat::Bgra8Unorm, &texels);
    let (h, a) = (128.0 / 255.0, 16.0 / 255.0);
    let s = srgb_to_linear(h);
    assert_near(
        read4(&dev, &view(&t, PixelFormat::Bgra8Unorm, rgb1)),
        [
            [1.0, 0.0, 0.0, 1.0],
            [0.0, 1.0, 0.0, 1.0],
            [0.0, 0.0, 1.0, 1.0],
            [h, h, h, 1.0],
        ],
        "X8 view",
    );
    assert_near(
        read4(&dev, &view(&t, PixelFormat::Bgra8UnormSrgb, NO_SWIZZLE)),
        [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, a],
            [0.0, 0.0, 1.0, h],
            [s, s, s, 0.0],
        ],
        "sRGB view",
    );
    assert_near(
        read4(&dev, &view(&t, PixelFormat::Bgra8UnormSrgb, rgb1)),
        [
            [1.0, 0.0, 0.0, 1.0],
            [0.0, 1.0, 0.0, 1.0],
            [0.0, 0.0, 1.0, 1.0],
            [s, s, s, 1.0],
        ],
        "sRGB X8 view",
    );
    let ts = texture(&dev, PixelFormat::Rgba8UnormSrgb, &texels);
    assert_near(
        read4(&dev, &view(&ts, PixelFormat::Rgba8Unorm, NO_SWIZZLE)),
        [
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 1.0, 0.0, a],
            [1.0, 0.0, 0.0, h],
            [h, h, h, 0.0],
        ],
        "UNORM view of an sRGB texture",
    );
    // a real reinterpretation still needs the usage
    assert!(
        t.view(PixelFormat::Rgba8Unorm, TextureType::D2, 0..1, 0..1)
            .is_err()
    );
}

fn le16(v: &[u16]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

#[test]
fn d3d9_packed_and_luminance_formats_read_as_d3d9_defines() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    use Swizzle::*;
    let (e5, e6, e4) = (16.0 / 31.0, 32.0 / 63.0, 8.0 / 15.0);
    let (h, q) = (128.0 / 255.0, 64.0 / 255.0);
    // D3DFMT_R5G6B5: red in bits 15-11
    let t = texture(
        &dev,
        PixelFormat::B5G6R5Unorm,
        &le16(&[0xf800, 0x07e0, 0x001f, 0x8410]),
    );
    assert_near(
        read4(&dev, &view(&t, PixelFormat::B5G6R5Unorm, NO_SWIZZLE)),
        [
            [1.0, 0.0, 0.0, 1.0],
            [0.0, 1.0, 0.0, 1.0],
            [0.0, 0.0, 1.0, 1.0],
            [e5, e6, e5, 1.0],
        ],
        "R5G6B5",
    );
    // D3DFMT_A1R5G5B5: alpha in bit 15, red in 14-10
    let t = texture(
        &dev,
        PixelFormat::BGR5A1Unorm,
        &le16(&[0xfc00, 0x03e0, 0x801f, 0x4210]),
    );
    assert_near(
        read4(&dev, &view(&t, PixelFormat::BGR5A1Unorm, NO_SWIZZLE)),
        [
            [1.0, 0.0, 0.0, 1.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 1.0],
            [e5, e5, e5, 0.0],
        ],
        "A1R5G5B5",
    );
    // X1R5G5B5: the same bits, alpha read as 1
    assert_near(
        read4(
            &dev,
            &view(&t, PixelFormat::BGR5A1Unorm, [Red, Green, Blue, One]),
        ),
        [
            [1.0, 0.0, 0.0, 1.0],
            [0.0, 1.0, 0.0, 1.0],
            [0.0, 0.0, 1.0, 1.0],
            [e5, e5, e5, 1.0],
        ],
        "X1R5G5B5",
    );
    // D3DFMT_A4R4G4B4: alpha 15-12, red 11-8, green 7-4, blue 3-0. ABGR4 reads the top
    // nibble as red, so (g, b, a, r) puts every channel back
    let t = texture(
        &dev,
        PixelFormat::ABGR4Unorm,
        &le16(&[0xff00, 0x00f0, 0xf00f, 0x8888]),
    );
    assert_near(
        read4(
            &dev,
            &view(&t, PixelFormat::ABGR4Unorm, [Green, Blue, Alpha, Red]),
        ),
        [
            [1.0, 0.0, 0.0, 1.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 1.0],
            [e4, e4, e4, e4],
        ],
        "A4R4G4B4",
    );
    // L8 as R8 (l, l, l, 1); A8L8 as RG8 (l, l, l, a); A8 as A8 (0, 0, 0, a)
    let t = texture(&dev, PixelFormat::R8Unorm, &[0, 255, 128, 64]);
    assert_near(
        read4(&dev, &view(&t, PixelFormat::R8Unorm, [Red, Red, Red, One])),
        [
            [0.0, 0.0, 0.0, 1.0],
            [1.0, 1.0, 1.0, 1.0],
            [h, h, h, 1.0],
            [q, q, q, 1.0],
        ],
        "L8",
    );
    let t = texture(
        &dev,
        PixelFormat::Rg8Unorm,
        &[255, 0, 0, 255, 128, 64, 64, 128],
    );
    assert_near(
        read4(
            &dev,
            &view(&t, PixelFormat::Rg8Unorm, [Red, Red, Red, Green]),
        ),
        [
            [1.0, 1.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
            [h, h, h, q],
            [q, q, q, h],
        ],
        "A8L8",
    );
    let t = texture(&dev, PixelFormat::A8Unorm, &[0, 255, 128, 64]);
    assert_near(
        read4(&dev, &view(&t, PixelFormat::A8Unorm, NO_SWIZZLE)),
        [
            [0.0, 0.0, 0.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
            [0.0, 0.0, 0.0, h],
            [0.0, 0.0, 0.0, q],
        ],
        "A8",
    );
}

#[test]
fn views_pass_metal_validation() {
    vmmate_gpulock::gpu_test_guard!();
    let tests = [
        "x8_swizzle_and_srgb_views_need_no_pixel_format_view",
        "d3d9_packed_and_luminance_formats_read_as_d3d9_defines",
    ];
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(tests)
        .args(["--exact", "--test-threads=1", "--nocapture"])
        .env("MTL_DEBUG_LAYER", "1")
        .env(vmmate_gpulock::HELD_BY_VAR, std::process::id().to_string())
        .env("MTL_DEBUG_LAYER_ERROR_MODE", "assert")
        .env("MTL_DEBUG_LAYER_WARNING_MODE", "nslog")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("Metal API Validation Enabled"),
        "the validation layer did not load:\n{text}"
    );
    assert!(
        out.status.success() && !text.contains("failed assertion"),
        "Metal API validation failed ({}):\n{text}",
        out.status
    );
    assert_eq!(text.matches("... ok").count(), tests.len(), "{text}");
}
