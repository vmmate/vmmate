//! GPU self-tests behind chip-dependent capability answers (docs/designs/b3-dx12-ue5.md §5.2,
//! §11.2 item 2, eng review A3/A4/E5).
//!
//! **ulong atomics.** Metal's `atomic_max` / `atomic_min` on `ulong` (device memory, and
//! `texture<ulong>` over RG32Uint with ShaderAtomic usage) exist on Apple9, and on Apple8 with
//! Mac2; they fail on M1-class GPUs. Order: the family gate first (no compile on a GPU that
//! cannot have them), then compile a 64-thread kernel, then run it once with a
//! 2 s limit and compare exact values. A compile error, a failed or late command buffer or a
//! wrong value answers FALSE. `VMMATE_GPUCAPS_NO_ATOMIC64=1` forces FALSE (testing the M1
//! branch). Run once per process; the result goes into the hello (`ATOMIC64`) and decides
//! whether RG32 UAV textures get ShaderAtomic usage.
//!
//! **AIR** (BET-SHADER C2, `air`). Before the first compute shader built from AIR, the golden
//! kernels of vmmate-air (fill, saxpy, a threadgroup reduce with atomics; one metallib, one
//! module each) load through newLibraryWithData and run once, with a 2 s limit, and their
//! buffers are compared exactly. A load alone cannot catch a library Metal accepts and then
//! mis-executes (DXMT 0.71's no-op case). Any failure turns AIR off for the process: every
//! compute shader then builds from MSL (counted as `air_fb_selftest`).
//!
//! **HWLD** (`hwld`). Before the first shader is translated, one dispatch per texture
//! class reads out of range (coordinates, mips, slices, 3D depth, sample index, sub-range,
//! swizzled, depth and stencil views, texture buffers) and converts NaN, infinities and
//! out-of-range floats to integers; every value must be D3D's. A pass lets the translators
//! read textures and convert floats with no emulation (`MslOpt::HWLD`).

use std::sync::OnceLock;
use std::time::{Duration, Instant};
use vmmate_metal::{Device, PixelFormat, StorageMode, TextureDesc, TextureType, TextureUsage};

const SRC: &str = r#"#include <metal_stdlib>
using namespace metal;
kernel void vmm_atomic64_selftest(device ulong *b [[buffer(0)]],
                                  texture2d<ulong, access::read_write> t [[texture(0)]],
                                  uint i [[thread_position_in_grid]]) {
    atomic_max_explicit((device atomic_ulong *)&b[0], (ulong(i) << 40) | 0x123456789ul, memory_order_relaxed);
    atomic_min_explicit((device atomic_ulong *)&b[1], (ulong(i + 7u) << 33) | 0xFFul, memory_order_relaxed);
    t.atomic_max(uint2(1u, 0u), (ulong(i) << 40) | 0xABCDEF01ul);
    t.atomic_min(uint2(0u, 0u), (ulong(i + 3u) << 36) | 5ul);
}
kernel void vmm_atomic64_readback(device ulong *b [[buffer(0)]],
                                  texture2d<ulong, access::read_write> t [[texture(0)]]) {
    b[2] = t.read(uint2(1u, 0u)).x;
    b[3] = t.read(uint2(0u, 0u)).x;
}
"#;

const THREADS: u64 = 64;

/// The values a correct GPU leaves (buffer max, buffer min, texture max, texture min).
fn expected() -> [u64; 4] {
    let n = THREADS - 1;
    [
        (n << 40) | 0x1_2345_6789,
        (7 << 33) | 0xFF,
        (n << 40) | 0xABCD_EF01,
        (3 << 36) | 5,
    ]
}

/// The family gate: Apple9, or Apple8 with Mac2 (MTLGPUFamilyMac2 = 2002).
pub(crate) fn family_allows(apple_family: u32, mac2: bool) -> bool {
    apple_family >= 9 || (apple_family >= 8 && mac2)
}

/// Whether `VMMATE_D3D12_CAPS` selects the `next` answers (vmmate-d3d12 `Mode::parse`).
pub(crate) fn caps_next_env(v: Option<&str>) -> bool {
    matches!(v.map(str::trim), Some("next"))
}

static RESULT: OnceLock<bool> = OnceLock::new();

/// The self-test's answer if it has run in this process (None: not run, e.g. the default
/// caps mode). Shader translation declares SM 6.6 64-bit typed UAV textures `ulong` only on
/// `Some(true)`; otherwise they keep the 32-bit pair type that compiles on every GPU.
pub fn atomic64_known() -> Option<bool> {
    RESULT.get().copied()
}

/// Whether `VMMATE_GPUCAPS_NO_ATOMIC64` asks for the no-atomics answer.
fn forced_off(v: Option<&str>) -> bool {
    matches!(v.map(str::trim), Some("1"))
}

/// Whether this GPU runs Metal's ulong atomic min/max correctly (cached per process; the first
/// call runs the test, ~ms with Metal's shader cache warm).
pub fn atomic64(dev: &Device) -> bool {
    *RESULT.get_or_init(|| {
        if forced_off(
            vmmate_brand::var("VMMATE_GPUCAPS_NO_ATOMIC64")
                .ok()
                .as_deref(),
        ) {
            eprintln!("vmmate-gpu: ulong atomics off (VMMATE_GPUCAPS_NO_ATOMIC64=1)");
            return false;
        }
        let c = dev.gpu_caps();
        if !family_allows(c.apple_family, dev.supports_family(2002)) {
            return false;
        }
        let t0 = Instant::now();
        let r = run(dev);
        eprintln!(
            "vmmate-gpu: ulong atomics self-test {} in {} us",
            match &r {
                Ok(()) => "passed".to_string(),
                Err(e) => format!("failed ({e})"),
            },
            t0.elapsed().as_micros()
        );
        r.is_ok()
    })
}

/// Whether render encoders on this device take a depth test range: macOS 26, the Apple10
/// family and a real
/// render encoder (an attachment-less 1x1 pass, never committed) answering
/// `respondsToSelector:` for `setDepthTestMinBound:maxBound:`. Cached per process; the
/// hello's DEPTH_BOUNDS bit (VMMATE_D3D12_RASTER) follows it.
pub fn depth_test_bounds(dev: &Device) -> bool {
    static HAS: OnceLock<bool> = OnceLock::new();
    *HAS.get_or_init(|| {
        if !vmmate_metal::depth_test_bounds_supported(dev) {
            return false;
        }
        let Ok(q) = dev.new_queue() else {
            return false;
        };
        let mut cb = q.command_buffer();
        let has = cb
            .render_pass(&vmmate_metal::RenderPass {
                colors: &[],
                depth: None,
                empty_size: Some((1, 1)),
            })
            .has_depth_test_bounds();
        cb.end_encoding();
        eprintln!(
            "vmmate-gpu: depth test bounds {}",
            if has {
                "on the render encoder"
            } else {
                "missing on the render encoder"
            }
        );
        has
    })
}

static AIR: OnceLock<bool> = OnceLock::new();

/// The AIR self-test's answer if it has run in this process.
pub fn air_known() -> Option<bool> {
    AIR.get().copied()
}

/// Whether this process may build shaders from AIR (cached per process; the first call runs the
/// golden kernels, a few ms with Metal's shader cache warm, ~100 ms cold).
pub fn air(dev: &Device) -> bool {
    *AIR.get_or_init(|| {
        let t0 = Instant::now();
        let r = if crate::air::test_mode() == crate::air::TestMode::FailSelftest {
            Err("failed by the test knob".to_string())
        } else {
            run_air(dev)
        };
        eprintln!(
            "vmmate-gpu: AIR self-test {} in {} us",
            match &r {
                Ok(()) => "passed".to_string(),
                Err(e) => format!("failed ({e}): compute shaders build from MSL"),
            },
            t0.elapsed().as_micros()
        );
        r.is_ok()
    })
}

fn run_air(dev: &Device) -> Result<(), String> {
    let _pool = vmmate_metal::Pool::new();
    let bytes = vmmate_air::golden::library(&crate::air::target(), None, &Default::default())?;
    let lib = dev.library_from_data(&bytes)?;
    let cases = vmmate_air::golden::cases();
    let mut runs = Vec::with_capacity(cases.len());
    for c in &cases {
        let p = dev.new_compute_pipeline(&lib.function(c.kernel)?)?;
        let bufs = c
            .buffers
            .iter()
            .map(|b| dev.new_buffer_with_bytes(&b.init))
            .collect::<Result<Vec<_>, _>>()?;
        runs.push((p, bufs));
    }
    let q = dev.new_queue()?;
    let mut cb = q.command_buffer();
    {
        let e = cb.compute();
        for (c, (p, bufs)) in cases.iter().zip(&runs) {
            e.set_pipeline(p);
            for (g, b) in c.buffers.iter().zip(bufs) {
                e.set_buffer(g.index, b, 0)?;
            }
            e.dispatch((c.grid / c.threadgroup, 1, 1), (c.threadgroup, 1, 1));
        }
    }
    cb.commit();
    match cb.wait_for(Duration::from_secs(2)) {
        None => return Err("timeout".into()),
        Some(r) => r?,
    }
    for (c, (_, bufs)) in cases.iter().zip(&runs) {
        for (g, b) in c.buffers.iter().zip(bufs) {
            let Some(want) = &g.expect else {
                continue;
            };
            let mut got = vec![0u8; want.len()];
            b.read(0, &mut got)?;
            if &got != want {
                return Err(format!("{}: wrong values in buffer {}", c.kernel, g.index));
            }
        }
    }
    Ok(())
}

fn run(dev: &Device) -> Result<(), String> {
    let lib = dev.compile(SRC)?;
    let k = dev.new_compute_pipeline(&lib.function("vmm_atomic64_selftest")?)?;
    let rb = dev.new_compute_pipeline(&lib.function("vmm_atomic64_readback")?)?;
    let mut init = Vec::with_capacity(32);
    for v in [0u64, u64::MAX, 0, 0] {
        init.extend_from_slice(&v.to_le_bytes());
    }
    let buf = dev.new_buffer_with_bytes(&init)?;
    let tex = dev.new_texture(&TextureDesc {
        ty: TextureType::D2,
        format: PixelFormat::Rg32Uint,
        width: 2,
        height: 1,
        depth: 1,
        levels: 1,
        slices: 1,
        samples: 1,
        usage: TextureUsage::SHADER_READ | TextureUsage::SHADER_WRITE | TextureUsage::SHADER_ATOMIC,
        storage: StorageMode::Shared,
        cpu_optimized: false,
    })?;
    let mut texels = Vec::with_capacity(16);
    for v in [u64::MAX, 0u64] {
        texels.extend_from_slice(&v.to_le_bytes());
    }
    tex.upload_to(0, 0, (0, 0, 2, 1), &texels, 16)?;
    let q = dev.new_queue()?;
    let mut cb = q.command_buffer();
    {
        let e = cb.compute();
        e.set_pipeline(&k);
        e.set_buffer(0, &buf, 0)?;
        e.set_texture(0, &tex);
        e.dispatch((1, 1, 1), (THREADS as u32, 1, 1));
    }
    cb.commit();
    // the readback in a second command buffer: Metal orders it after the atomics
    let mut cb2 = q.command_buffer();
    {
        let e = cb2.compute();
        e.set_pipeline(&rb);
        e.set_buffer(0, &buf, 0)?;
        e.set_texture(0, &tex);
        e.dispatch((1, 1, 1), (1, 1, 1));
    }
    cb2.commit();
    // one deadline for both command buffers (review b3b LOW: not 2 s each)
    let deadline = Instant::now() + Duration::from_secs(2);
    for c in [&cb, &cb2] {
        match c.wait_for(deadline.saturating_duration_since(Instant::now())) {
            None => return Err("timeout".into()),
            Some(r) => r?,
        }
    }
    let mut out = [0u8; 32];
    buf.read(0, &mut out)?;
    let got: Vec<u64> = out
        .chunks(8)
        .map(|c| u64::from_le_bytes(c.try_into().unwrap_or_default()))
        .collect();
    if got != expected() {
        return Err(format!("wrong values {got:x?}"));
    }
    Ok(())
}

/// The HWLD self-test's kernels: each reads its texture at the coordinates in buffer 0
/// (x, y, mip or sample, slice or z) and stores the texel's bits; `vmm_hwld_cvt` converts
/// the floats in buffer 0 to uint and int. The values come from buffers, so the compiler
/// cannot fold them.
const HWLD_SRC: &str = r#"#include <metal_stdlib>
using namespace metal;
kernel void vmm_hwld_f2(texture2d<float> t [[texture(0)]], device const uint4 *c [[buffer(0)]], device float4 *o [[buffer(1)]], uint i [[thread_position_in_grid]]) { uint4 p = c[i]; o[i] = t.read(p.xy, p.z); }
kernel void vmm_hwld_u2(texture2d<uint> t [[texture(0)]], device const uint4 *c [[buffer(0)]], device uint4 *o [[buffer(1)]], uint i [[thread_position_in_grid]]) { uint4 p = c[i]; o[i] = t.read(p.xy, p.z); }
kernel void vmm_hwld_i2(texture2d<int> t [[texture(0)]], device const uint4 *c [[buffer(0)]], device int4 *o [[buffer(1)]], uint i [[thread_position_in_grid]]) { uint4 p = c[i]; o[i] = t.read(p.xy, p.z); }
kernel void vmm_hwld_a2(texture2d_array<float> t [[texture(0)]], device const uint4 *c [[buffer(0)]], device float4 *o [[buffer(1)]], uint i [[thread_position_in_grid]]) { uint4 p = c[i]; o[i] = t.read(p.xy, p.w, p.z); }
kernel void vmm_hwld_f3(texture3d<float> t [[texture(0)]], device const uint4 *c [[buffer(0)]], device float4 *o [[buffer(1)]], uint i [[thread_position_in_grid]]) { uint4 p = c[i]; o[i] = t.read(uint3(p.xy, p.w), p.z); }
kernel void vmm_hwld_ms(texture2d_ms<float> t [[texture(0)]], device const uint4 *c [[buffer(0)]], device float4 *o [[buffer(1)]], uint i [[thread_position_in_grid]]) { uint4 p = c[i]; o[i] = t.read(p.xy, p.z); }
kernel void vmm_hwld_bf(texture_buffer<float> t [[texture(0)]], device const uint4 *c [[buffer(0)]], device float4 *o [[buffer(1)]], uint i [[thread_position_in_grid]]) { o[i] = t.read(c[i].x); }
kernel void vmm_hwld_bu(texture_buffer<uint> t [[texture(0)]], device const uint4 *c [[buffer(0)]], device uint4 *o [[buffer(1)]], uint i [[thread_position_in_grid]]) { o[i] = t.read(c[i].x); }
kernel void vmm_hwld_d2(depth2d<float> t [[texture(0)]], device const uint4 *c [[buffer(0)]], device float4 *o [[buffer(1)]], uint i [[thread_position_in_grid]]) { uint4 p = c[i]; o[i] = float4(t.read(p.xy, p.z), 0.0, 0.0, 1.0); }
kernel void vmm_hwld_da(depth2d_array<float> t [[texture(0)]], device const uint4 *c [[buffer(0)]], device float4 *o [[buffer(1)]], uint i [[thread_position_in_grid]]) { uint4 p = c[i]; o[i] = float4(t.read(p.xy, p.w, p.z), 0.0, 0.0, 1.0); }
kernel void vmm_hwld_cvt(device const float *f [[buffer(0)]], device uint4 *o [[buffer(1)]], uint i [[thread_position_in_grid]]) { o[i] = uint4(uint(f[i]), as_type<uint>(int(f[i])), 0u, 0u); }
"#;

static HWLD: OnceLock<bool> = OnceLock::new();

/// The HWLD self-test's answer if it has run in this process (None: not run). vmmate-gpu's
/// `shader::msl_opt` keeps `MslOpt::HWLD` only on `Some(true)`.
pub fn hwld_known() -> Option<bool> {
    HWLD.get().copied()
}

/// Whether this GPU returns D3D's results for a texture `ld` out of range and for `ftou` /
/// `ftoi`, with no emulation in the shader (`MslOpt::HWLD`): an out-of-range read
/// gives 0 in the format's components and the format default (1) in missing ones, for
/// coordinates, mips, slices, 3D depth, sample indexes, views (base mip, slice range,
/// swizzle), depth and stencil views and texture buffers; a conversion maps NaN to 0, rounds
/// toward zero and saturates. One dispatch per texture class with a 2 s limit, exact compare;
/// any failure answers false and the translators keep their guarded forms.
/// `VMMATE_GPUCAPS_NO_HWLD=1` forces false. Cached per process; the executor runs it before
/// any shader is translated.
pub fn hwld(dev: &Device) -> bool {
    *HWLD.get_or_init(|| {
        if forced_off(vmmate_brand::var("VMMATE_GPUCAPS_NO_HWLD").ok().as_deref()) {
            eprintln!("vmmate-gpu: hwld off (VMMATE_GPUCAPS_NO_HWLD=1)");
            return false;
        }
        let t0 = Instant::now();
        let r = run_hwld(dev);
        eprintln!(
            "vmmate-gpu: hwld self-test {} in {} us",
            match &r {
                Ok(n) => format!("passed ({n} cases)"),
                Err(e) => format!("failed ({e}): ld and ftou keep their guarded forms"),
            },
            t0.elapsed().as_micros()
        );
        r.is_ok()
    })
}

/// One texture class of the HWLD self-test: its kernel, texture and out-of-range reads.
struct HwldCase {
    name: &'static str,
    kernel: &'static str,
    tex: vmmate_metal::Texture,
    /// (x, y, mip or sample, slice or z), every one out of range.
    reads: Vec<[u32; 4]>,
    /// The format has no alpha (D3D: alpha reads 1), and whether its texels are integers.
    alpha_missing: bool,
    int: bool,
    /// A render target filled by clearing it (colour or depth) in each of its slices, before
    /// the reads; other textures are uploaded.
    clear: Option<HwldClear>,
}

#[derive(Clone, Copy)]
enum HwldClear {
    Color(u32),
    Depth(u32),
}

/// D3D's out-of-range texel: 0, alpha 1 when the format has none.
fn hwld_oob(alpha_missing: bool, int: bool) -> [u32; 4] {
    let one = if int { 1 } else { 1.0f32.to_bits() };
    [0, 0, 0, if alpha_missing { one } else { 0 }]
}

/// The float -> (uint, int) pairs D3D's ftou / ftoi give.
fn hwld_conversions() -> Vec<(f32, u32, i32)> {
    vec![
        (f32::NAN, 0, 0),
        (f32::INFINITY, u32::MAX, i32::MAX),
        (f32::NEG_INFINITY, 0, i32::MIN),
        (-1.0, 0, -1),
        (-0.5, 0, 0),
        (2.7, 2, 2),
        (-2.7, 0, -2),
        (2147483648.0, 2147483648, i32::MAX),
        (4294967040.0, 4294967040, i32::MAX),
        (4294967296.0, u32::MAX, i32::MAX),
        (5e9, u32::MAX, i32::MAX),
        (-3e9, 0, i32::MIN),
    ]
}

fn run_hwld(dev: &Device) -> Result<usize, String> {
    use vmmate_metal::{
        ColorTarget, DepthTarget, Layers, Load, RenderPass, Swizzle, TextureType as T,
    };
    let _pool = vmmate_metal::Pool::new();
    let lib = dev.compile(HWLD_SRC)?;
    let read = TextureUsage::SHADER_READ;
    let view = TextureUsage(read.0 | TextureUsage::PIXEL_FORMAT_VIEW.0);
    let target = TextureUsage(read.0 | TextureUsage::RENDER_TARGET.0);
    let tex = |ty, format, depth, levels, slices, samples, usage, storage| {
        dev.new_texture(&TextureDesc {
            ty,
            format,
            width: 4,
            height: 4,
            depth,
            levels,
            slices,
            samples,
            usage,
            storage,
            cpu_optimized: false,
        })
    };
    // every texel of every level and slice holds 0x55 bytes, so a GPU that clamps or masks an
    // out-of-range coordinate into the texture reads a value that is not D3D's
    let filled = |ty, format, bpp: usize, depth: u32, levels: u32, slices: u32, usage| {
        let t = tex(
            ty,
            format,
            depth,
            levels,
            slices,
            1,
            usage,
            StorageMode::Shared,
        )?;
        for l in 0..levels {
            let w = (4u32 >> l).max(1);
            let d = (depth >> l).max(1);
            let row = w as usize * bpp;
            let bytes = vec![0x55u8; row * w as usize * d as usize];
            for s in 0..slices {
                t.upload_box(l, s, ((0, 0, 0), (w, w, d)), &bytes, row, row * w as usize)?;
            }
        }
        Ok::<_, String>(t)
    };
    let d2 = |format, bpp| filled(T::D2, format, bpp, 1, 3, 1, read);
    // render targets (depth, stencil, multisample) are filled by clearing them in the command
    // buffer before the reads; one level, so a clamped mip lands on the cleared one
    let depth_array = tex(
        T::D2Array,
        PixelFormat::Depth32Float,
        1,
        1,
        2,
        1,
        target,
        StorageMode::Private,
    )?;
    let ds = tex(
        T::D2,
        PixelFormat::Depth32FloatStencil8,
        1,
        1,
        1,
        1,
        TextureUsage(view.0 | TextureUsage::RENDER_TARGET.0),
        StorageMode::Private,
    )?;
    let stencil = ds.view_swizzled(
        PixelFormat::X32Stencil8,
        T::D2,
        0..1,
        0..1,
        [Swizzle::Zero, Swizzle::Red, Swizzle::Zero, Swizzle::One],
    )?;
    let ms = tex(
        T::D2Multisample,
        PixelFormat::R16Float,
        1,
        1,
        1,
        4,
        target,
        StorageMode::Private,
    )?;
    let x8 = filled(T::D2, PixelFormat::Bgra8Unorm, 4, 1, 3, 1, view)?.view_swizzled(
        PixelFormat::Bgra8Unorm,
        T::D2,
        0..3,
        0..1,
        [Swizzle::Red, Swizzle::Green, Swizzle::Blue, Swizzle::One],
    )?;
    // a view of mips 1..3 and slice 1 of a 4x4x3 array: out of range against the view (2x2)
    let sub = filled(T::D2Array, PixelFormat::R8Unorm, 1, 1, 3, 3, read)?.view(
        PixelFormat::R8Unorm,
        T::D2Array,
        1..3,
        1..2,
    )?;
    // texture buffers over 0x55 words; the offset view (D3D FirstElement) has texels past its end
    let align = dev
        .texture_buffer_alignment(PixelFormat::R32Float)
        .max(dev.texture_buffer_alignment(PixelFormat::R32Uint))
        .max(16);
    let words = dev.new_buffer_with_bytes(&vec![0x55u8; align + 64])?;
    let buf_view = |format, offset, texels| words.texture_view(dev, format, offset, texels, read);
    let far: [[u32; 4]; 4] = [
        [0x4000, 0, 0, 0],
        [0, 0x1_0000, 0, 0],
        [0x8000_0000, 0, 0, 0],
        [0, 0, u32::MAX, 0],
    ];
    let mut plain: Vec<[u32; 4]> = vec![
        [4, 0, 0, 0],
        [0, 4, 0, 0],
        [u32::MAX, 0, 0, 0],
        [0, 0, 3, 0],
        [2, 2, 1, 0],
    ];
    plain.extend(far);
    let buffer_reads: &[[u32; 4]] = &[
        [8, 0, 0, 0],
        [u32::MAX, 0, 0, 0],
        [0x1_0000, 0, 0, 0],
        [0x8000_0000, 0, 0, 0],
    ];
    let case = |name, kernel, tex, reads: &[[u32; 4]], alpha_missing, int| HwldCase {
        name,
        kernel,
        tex,
        reads: reads.to_vec(),
        alpha_missing,
        int,
        clear: None,
    };
    let cleared = |c: HwldCase, how| HwldCase {
        clear: Some(how),
        ..c
    };
    let depth2 = || {
        tex(
            T::D2,
            PixelFormat::Depth32Float,
            1,
            1,
            1,
            1,
            target,
            StorageMode::Private,
        )
    };
    let cases = vec![
        case(
            "rgba8",
            "vmm_hwld_f2",
            d2(PixelFormat::Rgba8Unorm, 4)?,
            &plain,
            false,
            false,
        ),
        case(
            "r8",
            "vmm_hwld_f2",
            d2(PixelFormat::R8Unorm, 1)?,
            &plain,
            true,
            false,
        ),
        case(
            "rg16f",
            "vmm_hwld_f2",
            d2(PixelFormat::Rg16Float, 4)?,
            &plain,
            true,
            false,
        ),
        case(
            "r32f",
            "vmm_hwld_f2",
            d2(PixelFormat::R32Float, 4)?,
            &plain,
            true,
            false,
        ),
        case("x8 view", "vmm_hwld_f2", x8, &plain, true, false),
        case(
            "r32u",
            "vmm_hwld_u2",
            d2(PixelFormat::R32Uint, 4)?,
            &plain,
            true,
            true,
        ),
        case(
            "rgba8u",
            "vmm_hwld_u2",
            d2(PixelFormat::Rgba8Uint, 4)?,
            &plain,
            false,
            true,
        ),
        case(
            "r32i",
            "vmm_hwld_i2",
            d2(PixelFormat::R32Sint, 4)?,
            &plain,
            true,
            true,
        ),
        cleared(
            case("depth as 2d", "vmm_hwld_f2", depth2()?, &plain, true, false),
            HwldClear::Depth(1),
        ),
        cleared(
            case("depth2d", "vmm_hwld_d2", depth2()?, &plain, true, false),
            HwldClear::Depth(1),
        ),
        case("stencil view", "vmm_hwld_u2", stencil, &plain, true, true),
        case(
            "array",
            "vmm_hwld_a2",
            filled(T::D2Array, PixelFormat::R8Unorm, 1, 1, 3, 2, read)?,
            &[
                [0, 0, 0, 2],
                [0, 0, 0, u32::MAX],
                [0, 0, 0, 0x1_0000],
                [4, 0, 0, 1],
                [0x4000, 0, 0, 1],
            ],
            true,
            false,
        ),
        cleared(
            case(
                "depth2d_array",
                "vmm_hwld_da",
                depth_array,
                &[
                    [0, 0, 0, 2],
                    [0, 0, 0, 0x1_0000],
                    [4, 0, 0, 1],
                    [0, 0, 1, 0],
                ],
                true,
                false,
            ),
            HwldClear::Depth(2),
        ),
        case(
            "sub view",
            "vmm_hwld_a2",
            sub,
            &[
                [2, 0, 0, 0],
                [0, 2, 0, 0],
                [0, 0, 2, 0],
                [1, 1, 1, 0],
                [0, 0, 0, 1],
                [0x4000, 0, 0, 0],
            ],
            true,
            false,
        ),
        case(
            "3d",
            "vmm_hwld_f3",
            filled(T::D3, PixelFormat::R8Unorm, 1, 2, 2, 1, read)?,
            &[
                [0, 0, 0, 2],
                [0, 0, 0, 0x1_0000],
                [4, 0, 0, 0],
                [0, 0, 2, 0],
                [0, 0, u32::MAX, 0],
            ],
            true,
            false,
        ),
        cleared(
            case(
                "ms",
                "vmm_hwld_ms",
                ms,
                &[
                    [4, 0, 0, 0],
                    [0x4000, 0, 0, 0],
                    [0, 0, 4, 0],
                    [0, 0, u32::MAX, 0],
                    [0, 0, 0x1_0000, 0],
                ],
                true,
                false,
            ),
            HwldClear::Color(1),
        ),
        case(
            "buffer r32f",
            "vmm_hwld_bf",
            buf_view(PixelFormat::R32Float, 0, 8)?,
            buffer_reads,
            true,
            false,
        ),
        case(
            "buffer rgba8",
            "vmm_hwld_bf",
            buf_view(PixelFormat::Rgba8Unorm, 0, 8)?,
            buffer_reads,
            false,
            false,
        ),
        case(
            "buffer r32u",
            "vmm_hwld_bu",
            buf_view(PixelFormat::R32Uint, 0, 8)?,
            buffer_reads,
            true,
            true,
        ),
        case(
            "buffer at an offset",
            "vmm_hwld_bu",
            buf_view(PixelFormat::R32Uint, align, 4)?,
            &[[4, 0, 0, 0], [5, 0, 0, 0], [0x1_0000, 0, 0, 0]],
            true,
            true,
        ),
    ];
    let conv = hwld_conversions();
    let floats: Vec<u8> = conv.iter().flat_map(|c| c.0.to_le_bytes()).collect();
    // each case's reads, then one in-range read at (0, 0, 0, 0) that must see the fill
    let mut runs = Vec::with_capacity(cases.len() + 1);
    for c in &cases {
        let coords: Vec<u8> = c
            .reads
            .iter()
            .chain(std::iter::once(&[0u32; 4]))
            .flatten()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let n = c.reads.len() + 1;
        let p = dev.new_compute_pipeline(&lib.function(c.kernel)?)?;
        runs.push((
            p,
            dev.new_buffer_with_bytes(&coords)?,
            dev.new_buffer(n * 16)?,
            n,
        ));
    }
    let cvt = (
        dev.new_compute_pipeline(&lib.function("vmm_hwld_cvt")?)?,
        dev.new_buffer_with_bytes(&floats)?,
        dev.new_buffer(conv.len() * 16)?,
        conv.len(),
    );
    let q = dev.new_queue()?;
    let mut cb = q.command_buffer();
    let clear = [0.5f64; 4];
    let single = |first| Layers { first, count: 1 };
    let depth_pass = |cb: &mut vmmate_metal::CommandBuffer, t, layer| {
        cb.render_pass(&RenderPass {
            colors: &[],
            depth: Some(DepthTarget {
                texture: t,
                depth: Load::Clear(0.5),
                stencil: Load::Clear(0x55),
                layers: single(layer),
            }),
            empty_size: None,
        });
        cb.end_encoding();
    };
    depth_pass(&mut cb, &ds, 0);
    for c in &cases {
        match c.clear {
            Some(HwldClear::Depth(n)) => (0..n).for_each(|l| depth_pass(&mut cb, &c.tex, l)),
            Some(HwldClear::Color(n)) => {
                for l in 0..n {
                    cb.render_pass(&RenderPass::colors(&[Some(ColorTarget {
                        texture: &c.tex,
                        load: Load::Clear(clear),
                        layers: single(l),
                    })]));
                    cb.end_encoding();
                }
            }
            None => {}
        }
    }
    {
        let e = cb.compute();
        for (i, (p, inp, out, n)) in runs.iter().chain(std::iter::once(&cvt)).enumerate() {
            e.set_pipeline(p);
            e.set_buffer(0, inp, 0)?;
            e.set_buffer(1, out, 0)?;
            if let Some(c) = cases.get(i) {
                e.set_texture(0, &c.tex);
            }
            e.dispatch((1, 1, 1), (*n as u32, 1, 1));
        }
    }
    cb.commit();
    match cb.wait_for(Duration::from_secs(2)) {
        None => return Err("timeout".into()),
        Some(r) => r?,
    }
    let words_of = |b: &vmmate_metal::Buffer, n: usize| -> Result<Vec<u32>, String> {
        let mut raw = vec![0u8; n * 16];
        b.read(0, &mut raw)?;
        Ok(raw
            .chunks(4)
            .map(|w| u32::from_le_bytes(w.try_into().unwrap_or_default()))
            .collect())
    };
    let mut checked = 0;
    for (c, (_, _, out, n)) in cases.iter().zip(&runs) {
        let got = words_of(out, *n)?;
        let want = hwld_oob(c.alpha_missing, c.int);
        let (oob, inside) = got.split_at(got.len() - 4);
        if inside == want {
            return Err(format!(
                "{}: an in-range read gave the out-of-range value {want:x?}",
                c.name
            ));
        }
        for (r, texel) in c.reads.iter().zip(oob.chunks(4)) {
            if texel != want {
                return Err(format!(
                    "{} read {r:?} gave {texel:x?}, D3D {want:x?}",
                    c.name
                ));
            }
            checked += 1;
        }
    }
    let got = words_of(&cvt.2, cvt.3)?;
    for ((f, u, i), w) in conv.iter().zip(got.chunks(4)) {
        if w[0] != *u || w[1] as i32 != *i {
            return Err(format!(
                "conversion of {f} gave ({}, {}), D3D ({u}, {i})",
                w[0], w[1] as i32
            ));
        }
        checked += 1;
    }
    Ok(checked)
}

/// **KEEP** (block TBDR-PIXEL, `VMMATE_TBDR_KEEP`). Metal's contract for a DontCare store is
/// "contents undefined"; KEEP relies on Apple GPUs writing nothing back, so that a loaded
/// attachment no draw wrote keeps its memory (and its lossless-compression metadata). Run once
/// per process on its own thread and queue: compressed private Rgba16Float, Rgba8Unorm and
/// Depth32Float_Stencil8 textures get noisy and constant regions; a pass loads them, draws a
/// depth-and-stencil-tested full-screen triangle that writes nothing and ends DontCare; a pass
/// rewrites the same depth (depth stored, the rest DontCare); a pass loads depth and stencil
/// DontCare and stores them DontCare under a draw that touches neither; a pass loads and
/// rewrites depth and colours while the stencil plane of the same texture loads and stores
/// DontCare (BLIND's main shape); every byte of every aspect must be what it was, on a 256x256
/// and an 858x540 target. Until it passes (or after it failed or ran out of
/// time) KEEP and BLIND stay off.
const KEEP_SRC: &str = r#"#include <metal_stdlib>
using namespace metal;
struct V { float4 pos [[position]]; };
vertex V keep_full(uint vid [[vertex_id]]) {
    float2 p = float2((vid << 1) & 2, vid & 2);
    V o; o.pos = float4(p * 2.0 - 1.0, 0.0, 1.0); return o;
}
vertex V keep_half(uint vid [[vertex_id]]) {
    float2 p = vid == 0 ? float2(-1.0, -1.0) : (vid == 1 ? float2(1.0, -1.0) : float2(-1.0, 1.0));
    V o; o.pos = float4(p, 0.0, 1.0); return o;
}
struct F { float4 c0 [[color(0)]]; float4 c1 [[color(1)]]; float d [[depth(any)]]; };
fragment F keep_fill(V in [[stage_in]]) {
    uint2 p = uint2(in.pos.xy);
    uint h = (p.x * 73856093u) ^ (p.y * 19349663u);
    h ^= h >> 13; h *= 0x5bd1e995u; h ^= h >> 15;
    F o;
    o.c0 = float4(float(h & 255u) / 255.0, float((h >> 8) & 255u) / 255.0,
                  p.x < 64u ? 0.25 : float((h >> 16) & 255u) / 255.0, 1.0);
    o.c1 = o.c0.zyxw;
    o.d = p.y < 64u ? 0.5 : float((h >> 4) & 0xffffu) / 65535.0;
    return o;
}
"#;

const KEEP_SIZE: u32 = 256;
static KEEP_STATE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Whether the KEEP self-test passed in this process (false while it runs).
pub fn keep_ready() -> bool {
    KEEP_STATE.load(std::sync::atomic::Ordering::Acquire) == 2
}

/// Starts the KEEP self-test once per process on its own thread.
pub fn keep_start(dev: &Device) {
    use std::sync::atomic::Ordering;
    if KEEP_STATE
        .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let dev = dev.clone();
    let spawned = std::thread::Builder::new()
        .name("vmmate-gpu-keeptest".into())
        .spawn(move || {
            let mut r = keep(&dev);
            // a GPU busy with the title's first frames: one more try later
            if r.as_ref().is_err_and(|e| e == "timed out") {
                std::thread::sleep(Duration::from_secs(30));
                r = keep(&dev);
            }
            if let Err(e) = &r {
                eprintln!("vmmate-gpu tbdr keep: self-test failed ({e}): unwritten attachments stay stored");
            }
            KEEP_STATE.store(if r.is_ok() { 2 } else { 3 }, Ordering::Release);
        });
    if let Err(e) = spawned {
        eprintln!("vmmate-gpu tbdr keep: self-test thread: {e} (KEEP off)");
        KEEP_STATE.store(3, Ordering::Release);
    }
}

/// The KEEP self-test (see [`KEEP_SRC`]): Ok when every aspect kept its bytes, on a
/// tile-aligned and a non-tile-multiple target (edge tiles).
pub fn keep(dev: &Device) -> Result<(), String> {
    keep_at(dev, KEEP_SIZE, KEEP_SIZE)?;
    keep_at(dev, 858, 540)
}

fn keep_at(dev: &Device, w: u32, h: u32) -> Result<(), String> {
    use vmmate_metal::{
        Aspect, Attachment, AttachmentBlend, ColorTarget, CompareFunction, DepthStencilDesc,
        DepthTarget, Layers, Load, PipelineDesc, Primitive, RenderPass, Stencil, StencilFace,
        StencilOp, Store,
    };
    let px = (w * h) as usize;
    let queue = dev.new_queue()?;
    let lib = dev.compile(KEEP_SRC)?;
    let (full, half, fill) = (
        lib.function("keep_full")?,
        lib.function("keep_half")?,
        lib.function("keep_fill")?,
    );
    let tex = |format| {
        dev.new_texture(&TextureDesc {
            ty: TextureType::D2,
            format,
            width: w,
            height: h,
            depth: 1,
            levels: 1,
            slices: 1,
            samples: 1,
            usage: TextureUsage::RENDER_TARGET | TextureUsage::SHADER_READ,
            storage: StorageMode::Private,
            cpu_optimized: false,
        })
    };
    let (c0, c1, ds) = (
        tex(PixelFormat::Rgba16Float)?,
        tex(PixelFormat::Rgba8Unorm)?,
        tex(PixelFormat::Depth32FloatStencil8)?,
    );
    let colors = [
        Some(PixelFormat::Rgba16Float),
        Some(PixelFormat::Rgba8Unorm),
    ];
    let pipe = |vertex, mask: u8| {
        let blend = [AttachmentBlend {
            blend: None,
            write_mask: mask,
        }; 2];
        dev.new_render_pipeline(&PipelineDesc {
            vertex,
            fragment: Some(&fill),
            colors: &colors,
            depth: Some(PixelFormat::Depth32FloatStencil8),
            blend: &blend,
            alpha_to_coverage: false,
            samples: 1,
            input_primitive: None,
            attributes: &[],
            layouts: &[],
        })
    };
    let (write_all, depth_only, read_only) = (
        pipe(&half, vmmate_metal::write_mask::ALL)?,
        pipe(&half, 0)?,
        pipe(&full, 0)?,
    );
    let face = |compare, op| StencilFace {
        compare,
        fail: op,
        depth_fail: op,
        pass: op,
    };
    let stencil = |compare, op| Stencil {
        front: face(compare, op),
        back: face(compare, op),
        read_mask: 0xff,
        write_mask: 0xff,
    };
    let fill_ds = dev.new_depth_stencil_state(&DepthStencilDesc {
        depth_compare: CompareFunction::Always,
        depth_write: true,
        stencil: Some(stencil(CompareFunction::Always, StencilOp::Replace)),
    })?;
    let test_ds = dev.new_depth_stencil_state(&DepthStencilDesc {
        depth_compare: CompareFunction::LessEqual,
        depth_write: false,
        stencil: Some(stencil(CompareFunction::Equal, StencilOp::Keep)),
    })?;
    let depth_ds = dev.new_depth_stencil_state(&DepthStencilDesc {
        depth_compare: CompareFunction::Always,
        depth_write: true,
        stencil: None,
    })?;
    let blind_ds = dev.new_depth_stencil_state(&DepthStencilDesc {
        depth_compare: CompareFunction::Always,
        depth_write: false,
        stencil: None,
    })?;
    // (bytes per pixel of each image read back: c0, c1, depth, stencil)
    let sizes = [8usize, 4, 4, 1];
    let total: usize = sizes.iter().map(|b| b * px).sum();
    let snap = |cb: &mut vmmate_metal::CommandBuffer, dst: &vmmate_metal::Buffer| {
        let b = cb.blit();
        let whole = ((0, 0, 0), (w, h, 1));
        let mut off = 0usize;
        b.copy_texture_to_buffer(&c0, 0, 0, (0, 0, w, h), dst, off, 8 * w as usize)?;
        off += 8 * px;
        b.copy_texture_to_buffer(&c1, 0, 0, (0, 0, w, h), dst, off, 4 * w as usize)?;
        off += 4 * px;
        b.copy_aspect_to_buffer(
            &ds,
            Aspect::Depth,
            (0, 0),
            whole,
            dst,
            off,
            (4 * w as usize, 0),
        )?;
        off += 4 * px;
        b.copy_aspect_to_buffer(
            &ds,
            Aspect::Stencil,
            (0, 0),
            whole,
            dst,
            off,
            (w as usize, 0),
        )?;
        Ok::<(), String>(())
    };
    let (before, after) = (dev.new_buffer(total)?, dev.new_buffer(total)?);
    let targets = |load: [Load; 2]| -> [Option<ColorTarget<'_>>; 2] {
        [
            Some(ColorTarget {
                texture: &c0,
                load: load[0],
                layers: Layers::SINGLE,
            }),
            Some(ColorTarget {
                texture: &c1,
                load: load[1],
                layers: Layers::SINGLE,
            }),
        ]
    };
    let mut cb = queue.command_buffer();
    {
        let t = targets([
            Load::Clear([0.1, 0.2, 0.3, 1.0]),
            Load::Clear([0.9, 0.8, 0.7, 1.0]),
        ]);
        let e = cb.render_pass(&RenderPass {
            colors: &t,
            depth: Some(DepthTarget {
                texture: &ds,
                depth: Load::Clear(1.0),
                stencil: Load::Clear(0x5a),
                layers: Layers::SINGLE,
            }),
            empty_size: None,
        });
        e.set_pipeline(&write_all);
        e.set_depth_stencil_state(&fill_ds);
        e.set_stencil_reference(0xc3);
        e.draw(Primitive::Triangle, 0, 3, 1, 0);
    }
    snap(&mut cb, &before)?;
    let loaded = |cb: &mut vmmate_metal::CommandBuffer| {
        let t = targets([Load::Load, Load::Load]);
        let e = cb.render_pass_deferred(&RenderPass {
            colors: &t,
            depth: Some(DepthTarget {
                texture: &ds,
                depth: Load::Load,
                stencil: Load::Load,
                layers: Layers::SINGLE,
            }),
            empty_size: None,
        });
        for a in [
            Attachment::Color(0),
            Attachment::Color(1),
            Attachment::Depth,
            Attachment::Stencil,
        ] {
            e.set_store_if_written(a, 0);
        }
    };
    // pass 2: tested, nothing written
    loaded(&mut cb);
    if let Some(e) = cb.render_encoder() {
        e.set_pipeline(&read_only);
        e.set_depth_stencil_state(&test_ds);
        e.set_stencil_reference(0xc3);
        e.draw(Primitive::Triangle, 0, 3, 1, 0);
        if e.writes() & vmmate_metal::writes::ALL != 0 {
            return Err(format!(
                "write mask {:#x} for a draw that writes nothing",
                e.writes()
            ));
        }
    }
    // pass 3: the same depth written again (stored), colours and stencil not
    loaded(&mut cb);
    if let Some(e) = cb.render_encoder() {
        e.set_pipeline(&depth_only);
        e.set_depth_stencil_state(&depth_ds);
        e.draw(Primitive::Triangle, 0, 3, 1, 0);
        if e.writes() != vmmate_metal::writes::DEPTH {
            return Err(format!(
                "write mask {:#x} for a depth-only draw",
                e.writes()
            ));
        }
    }
    // pass 4 (BLIND): depth and stencil loaded and stored DontCare under a draw that
    // touches neither (the tile holds garbage, which must never reach memory)
    {
        let t = targets([Load::Load, Load::Load]);
        let e = cb.render_pass_deferred(&RenderPass {
            colors: &t,
            depth: Some(DepthTarget {
                texture: &ds,
                depth: Load::DontCare,
                stencil: Load::DontCare,
                layers: Layers::SINGLE,
            }),
            empty_size: None,
        });
        e.set_store_if_written(Attachment::Color(0), 0);
        e.set_store_if_written(Attachment::Color(1), 0);
        e.set_store(Attachment::Depth, Store::DontCare);
        e.set_store(Attachment::Stencil, Store::DontCare);
        e.set_pipeline(&read_only);
        e.set_depth_stencil_state(&blind_ds);
        e.draw(Primitive::Triangle, 0, 3, 1, 0);
        if e.writes() & vmmate_metal::writes::ALL != 0 {
            return Err(format!(
                "write mask {:#x} for a draw that touches no depth or stencil",
                e.writes()
            ));
        }
    }
    // pass 5 (BLIND's main shape): depth loaded and rewritten, colours rewritten (the same
    // values), the stencil plane of the same texture loaded and stored DontCare: no depth or
    // colour writeback may carry the stencil tile
    {
        let t = targets([Load::Load, Load::Load]);
        let e = cb.render_pass_deferred(&RenderPass {
            colors: &t,
            depth: Some(DepthTarget {
                texture: &ds,
                depth: Load::Load,
                stencil: Load::DontCare,
                layers: Layers::SINGLE,
            }),
            empty_size: None,
        });
        e.set_store_if_written(Attachment::Color(0), 0);
        e.set_store_if_written(Attachment::Color(1), 0);
        e.set_store_if_written(Attachment::Depth, 0);
        e.set_store(Attachment::Stencil, Store::DontCare);
        e.set_pipeline(&write_all);
        e.set_depth_stencil_state(&depth_ds);
        e.draw(Primitive::Triangle, 0, 3, 1, 0);
        if e.writes() != (0b11 | vmmate_metal::writes::DEPTH) {
            return Err(format!(
                "write mask {:#x} for a colour-and-depth draw",
                e.writes()
            ));
        }
    }
    snap(&mut cb, &after)?;
    cb.commit();
    match cb.wait_for(Duration::from_secs(2)) {
        Some(Ok(())) => {}
        Some(Err(e)) => return Err(e),
        None => return Err("timed out".into()),
    }
    let (mut a, mut b) = (vec![0u8; total], vec![0u8; total]);
    before.read(0, &mut a)?;
    after.read(0, &mut b)?;
    let stencil_at = total - px;
    let st = &a[stencil_at..];
    if !st.contains(&0x5a) || !st.contains(&0xc3) {
        return Err("the fill pass did not draw".into());
    }
    match a.iter().zip(&b).position(|(x, y)| x != y) {
        None => Ok(()),
        Some(i) => Err(format!("byte {i} of {total} changed")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// KEEP's premise on this GPU: loaded attachments no draw wrote, stored DontCare, keep
    /// every byte (colour, depth and stencil aspects; a depth-only rewrite stores depth).
    #[test]
    fn keep_selftest_passes_on_this_gpu() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = Device::system_default().expect("Metal device");
        assert_eq!(keep(&dev), Ok(()));
    }

    #[test]
    fn family_gate_follows_the_metal_feature_table() {
        assert!(
            !family_allows(7, true),
            "M1 (Apple7 + Mac2) has no ulong atomics"
        );
        assert!(!family_allows(8, false), "Apple8 without Mac2 (A15/A16)");
        assert!(family_allows(8, true), "M2: Apple8 + Mac2");
        assert!(family_allows(9, false), "M3 and later");
        assert!(family_allows(10, true));
    }

    #[test]
    fn only_next_selects_the_next_caps() {
        assert!(caps_next_env(Some("next")));
        assert!(caps_next_env(Some(" next ")));
        assert!(!caps_next_env(Some("current")));
        assert!(!caps_next_env(Some("legacy")));
        assert!(!caps_next_env(None));
    }

    #[test]
    fn env_forces_the_no_atomics_branch() {
        assert!(forced_off(Some("1")));
        assert!(forced_off(Some(" 1 ")));
        assert!(!forced_off(Some("0")));
        assert!(!forced_off(None));
    }

    #[test]
    fn hwld_expects_d3d_values() {
        assert_eq!(hwld_oob(true, false), [0, 0, 0, 0x3f80_0000]);
        assert_eq!(hwld_oob(true, true), [0, 0, 0, 1]);
        assert_eq!(hwld_oob(false, false), [0; 4]);
        for (f, u, i) in hwld_conversions() {
            if f.is_nan() {
                assert_eq!((u, i), (0, 0));
            } else {
                assert_eq!(u, f.clamp(0.0, u32::MAX as f32) as u32, "{f}");
                assert_eq!(i, f as i32, "{f}");
            }
        }
    }

    #[test]
    fn expected_values_are_the_last_thread_and_the_first() {
        let e = expected();
        assert_eq!(e[0] >> 40, THREADS - 1);
        assert_eq!(e[2] >> 40, THREADS - 1);
        assert_eq!(e[1], (7u64 << 33) | 0xFF);
        assert_eq!(e[3], (3u64 << 36) | 5);
    }
}
