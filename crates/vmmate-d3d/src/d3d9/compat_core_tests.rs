//! Recorder-level tests of VMMATE_D3D9_COMPAT's vertex textures (block D9a,
//! docs/designs/d3d9-compat.md): what a draw with a vs_3_0 `texldl` binds, with no executor
//! (they run wherever the crate's tests run).

use std::sync::Arc;

use vmmate_d3d9::format::d3dfmt;
use vmmate_d3d9::resource::{pool, usage};

use super::*;

/// vs_3_0; dcl_position v0; dcl_2d s0; dcl_position o0; texldl r0, v0, s0; add o0, v0, r0
/// (vmmate-d3d9's test assembler, tests/sm_common).
const VS_TEXLDL: [u32; 19] = [
    0xfffe0300, 0x0200001f, 0x80000000, 0x900f0000, 0x0200001f, 0x90000000, 0xa00f0800, 0x0200001f,
    0x80000000, 0xe00f0000, 0x0300005f, 0x800f0000, 0x90e40000, 0xa0e40800, 0x03000002, 0xe00f0000,
    0x90e40000, 0x80e40000, 0x0000ffff,
];

/// D3DVERTEXTEXTURESAMPLER0.
const VERTEX_SAMPLER0: u32 = 257;

fn image(r: &mut Recorder, g: &Arc<Graveyard>, kind: ImageKind, u: u32) -> Arc<Image> {
    Arc::new(
        create_image(
            Some(r),
            g,
            ImageDesc {
                kind,
                d3dfmt: d3dfmt::A8R8G8B8,
                width: 16,
                height: 16,
                depth: 1,
                levels: 1,
                usage: u,
                pool: pool::DEFAULT,
                samples: 1,
                lockable: false,
            },
        )
        .expect("image"),
    )
}

/// The vertex-stage texture and sampler slot 0 after one draw with the switch `on`.
fn vertex_bindings(on: bool) -> (u32, u32, u32) {
    COMPAT_TEST.with(|c| c.set(Some(on)));
    let mut r = Recorder::new_host().expect("recorder");
    let g = Arc::new(Graveyard::default());
    let rt = image(&mut r, &g, ImageKind::RenderTarget, usage::RENDERTARGET);
    let tex = image(&mut r, &g, ImageKind::Texture, 0);
    let mut core = Core::new(g.clone(), 16, 16, false);
    core.set_fvf(0x2);
    core.set_render_target(0, Some((rt, 0)));
    core.set_vertex_shader(Some(Arc::new(
        Shader9::new(VS_TEXLDL.to_vec(), &g).expect("vs_3_0"),
    )));
    core.set_texture(VERTEX_SAMPLER0, Some(tex.clone()));
    let v: [f32; 9] = [0.0, 0.0, 0.5, 1.0, 0.0, 0.5, 0.0, 1.0, 0.5];
    let bytes: Vec<u8> = v.iter().flat_map(|f| f.to_le_bytes()).collect();
    core.draw_up(&mut r, 4, 1, &bytes, 12).expect("draw");
    COMPAT_TEST.with(|c| c.set(None));
    let first = |s: &[u32]| s.first().copied().unwrap_or(0);
    (
        first(r.shader_resources(ShaderStage::Vertex)),
        first(r.samplers(ShaderStage::Vertex)),
        tex.srv,
    )
}

/// With the switch, the texture set on D3DVERTEXTEXTURESAMPLER0 is t0 of the vertex stage and
/// its sampler s0; without it nothing is bound there (the behaviour of before).
#[test]
fn vertex_textures_bind_with_the_switch_only() {
    let (view, sampler, srv) = vertex_bindings(true);
    assert_ne!(srv, 0);
    assert_eq!(view, srv);
    assert_ne!(sampler, 0);
    let (view, sampler, _) = vertex_bindings(false);
    assert_eq!((view, sampler), (0, 0));
}

/// After a draw whose vs_3_0 samples, a draw with a vertex shader that samples nothing (here
/// fixed function) unbinds the vertex stage's texture and sampler: no stale view stays bound;
/// the draw after that binds nothing more.
#[test]
fn vertex_textures_unbind_after_a_sampling_draw() {
    COMPAT_TEST.with(|c| c.set(Some(true)));
    let mut r = Recorder::new_host().expect("recorder");
    let g = Arc::new(Graveyard::default());
    let rt = image(&mut r, &g, ImageKind::RenderTarget, usage::RENDERTARGET);
    let tex = image(&mut r, &g, ImageKind::Texture, 0);
    let mut core = Core::new(g.clone(), 16, 16, false);
    core.set_fvf(0x2);
    core.set_render_target(0, Some((rt, 0)));
    core.set_vertex_shader(Some(Arc::new(
        Shader9::new(VS_TEXLDL.to_vec(), &g).expect("vs_3_0"),
    )));
    core.set_texture(VERTEX_SAMPLER0, Some(tex.clone()));
    let v: [f32; 9] = [0.0, 0.0, 0.5, 1.0, 0.0, 0.5, 0.0, 1.0, 0.5];
    let bytes: Vec<u8> = v.iter().flat_map(|f| f.to_le_bytes()).collect();
    let first = |s: &[u32]| s.first().copied().unwrap_or(0);
    core.draw_up(&mut r, 4, 1, &bytes, 12).expect("draw");
    assert_eq!(first(r.shader_resources(ShaderStage::Vertex)), tex.srv);
    core.set_vertex_shader(None);
    core.draw_up(&mut r, 4, 1, &bytes, 12)
        .expect("fixed-function draw");
    let after = (
        first(r.shader_resources(ShaderStage::Vertex)),
        first(r.samplers(ShaderStage::Vertex)),
    );
    core.draw_up(&mut r, 4, 1, &bytes, 12)
        .expect("second fixed-function draw");
    COMPAT_TEST.with(|c| c.set(None));
    assert_eq!(after, (0, 0), "stale vertex-stage binding");
    assert_eq!(first(r.shader_resources(ShaderStage::Vertex)), 0);
}

/// CheckDeviceFormat with D3DUSAGE_QUERY_VERTEXTEXTURE, and X8L8V8U8, with and without the
/// switch (d3d9-tables-o.md OF-6, OF-7).
#[test]
fn vertex_texture_and_x8l8v8u8_answers_follow_the_switch() {
    use vmmate_d3d9::format::Ext;
    use vmmate_d3d9::resource::check_device_format_ext as check;
    const VTF: u32 = 0x10_0000;
    const FILTER: u32 = 0x2_0000;
    const TEXTURE: u32 = 3;
    for on in [false, true] {
        let ext = Ext::compat(on);
        for f in [
            d3dfmt::R32F,
            d3dfmt::A32B32G32R32F,
            d3dfmt::A16B16G16R16F,
            d3dfmt::A8R8G8B8,
            d3dfmt::DXT5,
        ] {
            assert_eq!(check(VTF, TEXTURE, f, ext).is_ok(), on, "{f:#x} vtf {on}");
            assert_eq!(
                check(VTF | FILTER, TEXTURE, f, ext).is_ok(),
                on,
                "{f:#x} vtf filter {on}"
            );
        }
        // with a render target usage the render-target rules still apply
        assert_eq!(
            check(VTF | usage::RENDERTARGET, TEXTURE, d3dfmt::R32F, ext).is_ok(),
            on
        );
        assert!(check(VTF | usage::RENDERTARGET, TEXTURE, d3dfmt::DXT5, ext).is_err());
        for f in [d3dfmt::D24S8, d3dfmt::D16] {
            assert!(
                check(VTF, TEXTURE, f, ext).is_err(),
                "{f:#x} depth vtf {on}"
            );
        }
        assert_eq!(
            check(0, TEXTURE, d3dfmt::X8L8V8U8, ext).is_ok(),
            on,
            "X8L8V8U8 {on}"
        );
        assert!(check(usage::RENDERTARGET, TEXTURE, d3dfmt::X8L8V8U8, ext).is_err());
    }
    // nothing else changes: the formats Source probed that stay unsupported on Windows'
    // D3D10-class drivers (R8G8B8 / A4R4G4B4 / L8 / A8L8 targets, RAWZ, plain depth textures)
    let on = Ext::compat(true);
    for (u, f) in [
        (usage::RENDERTARGET, d3dfmt::R8G8B8),
        (usage::RENDERTARGET, d3dfmt::A4R4G4B4),
        (usage::RENDERTARGET, d3dfmt::L8),
        (usage::RENDERTARGET, d3dfmt::A8L8),
        (0, u32::from_le_bytes(*b"RAWZ")),
        (0, d3dfmt::D24S8),
        (FILTER, d3dfmt::D16),
    ] {
        assert_eq!(
            check(u, TEXTURE, f, on).is_ok(),
            check(u, TEXTURE, f, Ext::default()).is_ok(),
            "{f:#x} usage {u:#x}"
        );
    }
}
