//! Helpers for the translator feature tests: compile translated shaders, render a
//! full-screen pass into an RGBA32Float target and read exact floats back.
#![allow(
    dead_code,
    reason = "shared by several test binaries (or included by #[path]); each uses only part of it"
)]

pub mod raw;

use vmmate_dxbc::msl::{Options, Translated, translate_with};
use vmmate_metal::*;

pub fn device() -> Device {
    Device::system_default().expect("Metal device")
}

/// Translate and compile; panics with the MSL on failure.
pub fn compile(dev: &Device, bytes: &[u8]) -> (Translated, Function) {
    compile_with(dev, bytes, Options::default())
}

/// [`compile`] with translation options.
pub fn compile_with(dev: &Device, bytes: &[u8], opts: Options) -> (Translated, Function) {
    let t = translate_with(bytes, opts).unwrap_or_else(|e| panic!("translate: {e}"));
    let f = dev
        .compile(&t.source)
        .and_then(|l| l.function(t.entry))
        .unwrap_or_else(|e| panic!("{e}\n--- msl ---\n{}", t.source));
    (t, f)
}

pub fn floats(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

pub fn words(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

/// Draw `vs` + `ps` (no vertex buffers; `draw` issues the draw calls) into a w x h
/// RGBA32Float target cleared to (-1, -1, -1, -1); returns the pixels row-major.
pub fn render(
    dev: &Device,
    vs: &Function,
    ps: &Function,
    size: (u32, u32),
    draw: impl FnOnce(&mut RenderEncoder),
) -> Vec<[f32; 4]> {
    render_with(dev, vs, ps, size, &[], &[], draw)
}

/// `render` with a vertex descriptor.
pub fn render_with(
    dev: &Device,
    vs: &Function,
    ps: &Function,
    (w, h): (u32, u32),
    attributes: &[VertexAttribute],
    layouts: &[VertexLayout],
    draw: impl FnOnce(&mut RenderEncoder),
) -> Vec<[f32; 4]> {
    let _pool = Pool::new();
    let fmt = PixelFormat::Rgba32Float;
    let pipe = dev
        .new_render_pipeline(&PipelineDesc {
            vertex: vs,
            fragment: Some(ps),
            colors: &[Some(fmt)],
            depth: None,
            blend: &[],
            alpha_to_coverage: false,
            samples: 1,
            input_primitive: None,
            attributes,
            layouts,
        })
        .unwrap_or_else(|e| panic!("pipeline: {e}"));
    let target = dev
        .new_texture_2d(fmt, w, h, TextureUsage::RENDER_TARGET, StorageMode::Shared)
        .unwrap();
    let queue = dev.new_queue().unwrap();
    let mut cb = queue.command_buffer();
    let enc = cb.render_pass(&RenderPass::colors(&[Some(ColorTarget {
        texture: &target,
        load: Load::Clear([-1.0; 4]),
        layers: vmmate_metal::Layers::SINGLE,
    })]));
    enc.set_pipeline(&pipe);
    enc.set_viewport(0.0, 0.0, w as f32, h as f32, 0.0, 1.0);
    draw(enc);
    cb.commit();
    cb.wait().unwrap();
    let bytes = target.read_all().unwrap();
    bytes
        .chunks(16)
        .map(|p| {
            let f = |i: usize| f32::from_le_bytes(p[i * 4..i * 4 + 4].try_into().unwrap());
            [f(0), f(1), f(2), f(3)]
        })
        .collect()
}

/// Full-screen pass of the translated pixel shader `ps` (with the catalog's
/// full-screen vertex shader) into a w x h RGBA32Float target cleared to -1, binding
/// `frag` through the raw harness (samplers, any texture type). Returns the pixels.
pub fn render_raw(
    dev: &Device,
    ps_bytes: &[u8],
    size: (u32, u32),
    frag: &raw::Bindings<'_>,
) -> Vec<[f32; 4]> {
    render_raw_with(dev, ps_bytes, size, frag, Options::default())
}

/// [`render_raw`] with the pixel shader translated with `opts`.
pub fn render_raw_with(
    dev: &Device,
    ps_bytes: &[u8],
    (w, h): (u32, u32),
    frag: &raw::Bindings<'_>,
    opts: Options,
) -> Vec<[f32; 4]> {
    let _pool = Pool::new();
    let (_, vs) = compile(dev, &crate::shaders::fullscreen_vs());
    let (_, ps) = compile_with(dev, ps_bytes, opts);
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
    let target = dev
        .new_texture_2d(fmt, w, h, TextureUsage::RENDER_TARGET, StorageMode::Shared)
        .unwrap();
    let queue = dev.new_queue().unwrap();
    raw::draw(queue.raw(), &pipe, &target, frag, 3);
    target
        .read_all()
        .unwrap()
        .chunks(16)
        .map(|p| {
            let f = |i: usize| f32::from_le_bytes(p[i * 4..i * 4 + 4].try_into().unwrap());
            [f(0), f(1), f(2), f(3)]
        })
        .collect()
}

/// cb0 bytes from float4 rows.
pub fn cb_rows(rows: &[[f32; 4]]) -> Vec<u8> {
    rows.iter()
        .flatten()
        .flat_map(|f| f.to_le_bytes())
        .collect()
}

/// Full-screen triangle (3 vertices).
pub fn fullscreen(enc: &mut RenderEncoder) {
    enc.draw(Primitive::Triangle, 0, 3, 1, 0);
}
