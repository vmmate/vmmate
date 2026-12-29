//! Texture views through the ring: typeless textures with sRGB/UNORM views (OBS's
//! pattern), mip and array subresources, render passes with holes, view errors.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpu::ExecError;
use vmmate_gpucmd::cmd::{op, *};
use vmmate_gpucmd::{Cmd, Data, List};

const SAMPLING_PS: u32 = 40;
const POINT: u32 = 41;
const UV_VB: u32 = 42;

/// The canned scene plus a pixel shader returning t0.sample(s0, COLOR.xy), a point
/// sampler and a triangle whose COLOR is (0.5, 0.5, 0, 1) (samples the center).
fn rig() -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    #[rustfmt::skip]
    let verts = floats(&[
        -0.5, -0.5,  0.5, 0.5, 0.0, 1.0,
         0.0,  0.5,  0.5, 0.5, 0.0, 1.0,
         0.5, -0.5,  0.5, 0.5, 0.0, 1.0,
    ]);
    let ps = sampling_pixel_shader();
    rig.exec_cmds(&[
        Cmd::CreateShader {
            id: SAMPLING_PS,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps),
        },
        Cmd::CreateSampler {
            id: POINT,
            desc: sampler_desc(0, 3),
        },
        Cmd::CreateBuffer {
            id: UV_VB,
            desc: BufferDesc {
                size: verts.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&verts),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

fn texture(id: u32, format: u32, size: u32, mips: u32, slices: u32) -> Cmd<'static> {
    Cmd::CreateTexture2D {
        id,
        desc: Texture2DDesc {
            mip_levels: mips,
            array_size: slices,
            ..tex_desc(format, size, size)
        },
        row_pitch: 0,
        init: Data::None,
    }
}

fn view(id: u32, kind: ViewKind, desc: ViewDesc) -> Cmd<'static> {
    Cmd::CreateView { id, kind, desc }
}

fn vdesc(resource: u32, format: u32, dimension: u32, mip: u32, first_slice: u32) -> ViewDesc {
    ViewDesc {
        resource,
        format,
        dimension,
        mip,
        mip_levels: 1,
        first_slice,
        slices: 1,
    }
}

/// Draws the canned triangle (colour (0.2, 0.2, 0.2) with this ps cb) into `rtv`
/// cleared to black.
fn draw_into(rig: &mut Rig, rtv: u32, size: f32) {
    let vp = [Viewport {
        width: size,
        height: size,
        ..VIEWPORT[0]
    }];
    let colors = [ColorAttachment {
        rtv,
        load: LoadAction::Clear,
        clear: [0.0, 0.0, 0.0, 1.0],
    }];
    let ps_cb = floats(&[0.0, 0.0, -0.3, 0.0]);
    let mut cmds = frame_cmds(&ps_cb);
    cmds[0] = Cmd::BeginPass {
        colors: List::Slice(&colors),
        depth: DepthAttachment::default(),
    };
    cmds.pop(); // no Present
    cmds[2] = Cmd::SetViewports {
        viewports: List::Slice(&vp),
    };
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
}

/// Samples `srv` at its center into the canned RGBA8 target; returns the BGRA center
/// pixel and the errors.
fn sample(rig: &mut Rig, srv: u32) -> ([u8; 4], Vec<ExecError>) {
    sample_slots(rig, &[srv])
}

/// [`sample`] with `srvs` bound from slot 0 (empty: t0 left unbound).
fn sample_slots(rig: &mut Rig, srvs: &[u32]) -> ([u8; 4], Vec<ExecError>) {
    sample_with(rig, SAMPLING_PS, srvs)
}

/// [`sample_slots`] with pixel shader `ps`.
fn sample_with(rig: &mut Rig, ps: u32, srvs: &[u32]) -> ([u8; 4], Vec<ExecError>) {
    let vbs = [VertexBuffer {
        buffer: UV_VB,
        stride: 24,
        offset: 0,
    }];
    let samplers = [POINT];
    let ones = floats(&[1.0; 4]);
    let before = rig.frames.len();
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState { ps, ..state() },
        },
        Cmd::SetViewports {
            viewports: List::Slice(&VIEWPORT),
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&vbs),
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Vertex,
            slot: 0,
            bytes: &ones,
        },
        Cmd::SetShaderResources {
            stage: ShaderStage::Pixel,
            start_slot: 0,
            views: List::Slice(srvs),
        },
        Cmd::SetSamplers {
            stage: ShaderStage::Pixel,
            start_slot: 0,
            samplers: List::Slice(&samplers),
        },
        Cmd::Draw {
            vertex_count: 3,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        },
        Cmd::EndPass,
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
    ]);
    (rig.frames[before].px(8, 8), rig.take_errors())
}

fn present(rig: &mut Rig, id: u32) -> Presented {
    rig.exec_cmds(&[Cmd::Present {
        texture: id,
        hwnd: HWND,
        sync_interval: 0,
        flags: 0,
    }]);
    assert_eq!(rig.take_errors(), vec![]);
    rig.frames.pop().unwrap()
}

/// linear 0.2 encoded as sRGB = 0.4845 (123.6/255): GPUs round to 123 or 124.
fn is_srgb_0_2(v: u8) -> bool {
    (123..=124).contains(&v)
}

/// OBS: an R8G8B8A8_TYPELESS texture rendered through an sRGB RTV, then sampled
/// through a UNORM SRV (raw bytes) and an sRGB SRV (decoded back to linear).
/// D3D11: a texture slot the shader declares with no view bound reads zero, and the draw
/// runs (SDL3's renderer declares its YUV planes in every pixel shader; refusing such
/// draws left Woof!'s window black).
#[test]
fn unbound_texture_slots_read_zero() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    assert_eq!(sample_slots(&mut rig, &[]), ([0, 0, 0, 0], vec![]));
}

/// The same for a typed buffer slot (`Buffer<float4>`, a Metal texture buffer): Wine's
/// d2d1 declares two gradient buffers in its one pixel shader and binds the one a brush
/// uses (every Direct2D draw, its Clear included, was dropped before); d3d11's
/// test_buffer_srv draws with the view unbound.
#[test]
fn unbound_buffer_slots_read_zero() {
    vmmate_gpulock::gpu_test_guard!();
    const BUFFER_PS: u32 = 43;
    let mut rig = rig();
    let ps = buffer_load_pixel_shader();
    rig.exec_cmds(&[Cmd::CreateShader {
        id: BUFFER_PS,
        stage: ShaderStage::Pixel,
        dxbc: Data::Inline(&ps),
    }]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        sample_with(&mut rig, BUFFER_PS, &[]),
        ([0, 0, 0, 0], vec![])
    );
}

#[test]
fn typeless_texture_with_srgb_rtv_and_unorm_srv() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    rig.exec_cmds(&[
        texture(100, 27, 16, 1, 1), // R8G8B8A8_TYPELESS
        view(101, ViewKind::RenderTarget, vdesc(100, 29, 4, 0, 0)), // UNORM_SRGB
        view(102, ViewKind::ShaderResource, vdesc(100, 28, 4, 0, 0)), // UNORM
        view(103, ViewKind::ShaderResource, vdesc(100, 29, 4, 0, 0)), // UNORM_SRGB
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    draw_into(&mut rig, 101, 16.0);
    let raw = present(&mut rig, 100).px(8, 8);
    assert!(
        raw[..3].iter().all(|&v| is_srgb_0_2(v)) && raw[3] == 255,
        "{raw:?}"
    );
    let (unorm, e) = sample(&mut rig, 102);
    assert_eq!(e, vec![]);
    assert_eq!(unorm, raw, "UNORM SRV reads the encoded bytes");
    let (srgb, e) = sample(&mut rig, 103);
    assert_eq!(e, vec![]);
    assert_eq!(srgb, [51, 51, 51, 255], "sRGB SRV decodes to linear 0.2");
}

/// Mip chains (mip_levels 0 = full chain), subresource updates, SRVs and RTVs of one
/// level; array slices through 2D RTVs.
#[test]
fn mips_and_array_slices_are_addressed_by_subresource_and_views() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let fill = |v: u8, n: u32| vec![v; (n * n * 4) as usize];
    let (l0, l1) = (fill(10, 8), fill(200, 4));
    let update = |id, subresource, data| Cmd::UpdateSubresource {
        id,
        subresource,
        dst_box: None,
        row_pitch: 0,
        depth_pitch: 0,
        data: Data::Inline(data),
    };
    rig.exec_cmds(&[
        texture(110, DXGI_R8G8B8A8_UNORM, 8, 0, 1), // 4 levels
        update(110, 0, &l0),
        update(110, 1, &l1),
        view(111, ViewKind::ShaderResource, vdesc(110, 0, 4, 1, 0)), // mip 1 only
        view(
            112,
            ViewKind::ShaderResource,
            ViewDesc {
                mip_levels: u32::MAX, // all from 0
                ..vdesc(110, 0, 4, 0, 0)
            },
        ),
        view(113, ViewKind::RenderTarget, vdesc(110, 0, 4, 1, 0)), // mip 1
        view(114, ViewKind::ShaderResource, vdesc(110, 0, 4, 1, 0)),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(sample(&mut rig, 111), ([200, 200, 200, 200], vec![]));
    assert_eq!(sample(&mut rig, 112), ([10, 10, 10, 10], vec![]), "level 0");
    draw_into(&mut rig, 113, 4.0); // 4x4 level: the triangle covers texel (2, 2)
    let (mip2, e) = sample(&mut rig, 114);
    assert_eq!(e, vec![]);
    assert_eq!(mip2, [51, 51, 51, 255]);
    let (l0_again, _) = sample(&mut rig, 112);
    assert_eq!(
        l0_again,
        [10, 10, 10, 10],
        "rendering into mip 1 left level 0"
    );

    // Array: render into slice 2 through a 2D-array RTV of one slice; a 2D-array SRV
    // does not fit the shader's texture2d (Metal needs the exact type).
    rig.exec_cmds(&[
        texture(120, DXGI_R8G8B8A8_UNORM, 16, 1, 3),
        update(120, 2, &fill(77, 16)), // slice 2
        view(121, ViewKind::RenderTarget, vdesc(120, 0, 5, 0, 1)), // slice 1
        view(122, ViewKind::ShaderResource, vdesc(120, 0, 4, 0, 0)), // 2D: slice 0
        view(
            123,
            ViewKind::ShaderResource,
            ViewDesc {
                slices: 3,
                ..vdesc(120, 0, 5, 0, 0)
            },
        ),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    draw_into(&mut rig, 121, 16.0);
    assert_eq!(
        present(&mut rig, 121).px(8, 8),
        [51, 51, 51, 255],
        "slice 1"
    );
    assert_eq!(
        sample(&mut rig, 122),
        ([0, 0, 0, 0], vec![]),
        "slice 0 untouched"
    );
    // The shader samples a zero texture of its declared type instead (the draw is not
    // dropped; an unbound slot reads zeros the same way).
    assert_eq!(
        sample(&mut rig, 123),
        ([0, 0, 0, 0], vec![]),
        "array view on a texture2d slot"
    );
}

/// D3D allows unbound render-target slots between bound ones.
#[test]
fn passes_with_holes_render_into_later_slots() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let colors = [
        ColorAttachment {
            rtv: 0,
            load: LoadAction::Load,
            clear: [0.0; 4],
        },
        ColorAttachment {
            rtv: RTV,
            load: LoadAction::Clear,
            clear: [0.0, 1.0, 0.0, 1.0],
        },
    ];
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&colors),
            depth: DepthAttachment::default(),
        },
        Cmd::EndPass,
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(present(&mut rig, RT).px(3, 3), [0, 255, 0, 255]);
}

#[test]
fn bad_textures_and_views_are_errors() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    rig.exec_cmds(&[
        texture(130, 999, 8, 1, 1),                 // unknown format
        texture(131, DXGI_R8G8B8A8_UNORM, 8, 5, 1), // 8x8 has 4 levels
        texture(132, DXGI_R8G8B8A8_UNORM, 8, 4, 2),
        view(133, ViewKind::ShaderResource, vdesc(132, 0, 4, 4, 0)), // mip 4
        view(
            134,
            ViewKind::RenderTarget,
            ViewDesc {
                slices: 2, // layered, past the last slice
                ..vdesc(132, 0, 5, 0, 1)
            },
        ),
        view(135, ViewKind::ShaderResource, vdesc(132, 2, 4, 0, 0)), // RGBA32F of RGBA8
        view(136, ViewKind::ShaderResource, vdesc(132, 998, 4, 0, 0)),
        Cmd::UpdateSubresource {
            id: 132,
            subresource: 8, // 4 levels x 2 slices
            dst_box: None,
            row_pitch: 0,
            depth_pitch: 0,
            data: Data::Inline(&[0; 256]),
        },
    ]);
    let bad = |op, what| ExecError::BadValue { op, what };
    assert_eq!(
        rig.take_errors(),
        vec![
            ExecError::UnsupportedFormat {
                op: op::CREATE_TEXTURE2D,
                format: 999,
            },
            bad(op::CREATE_TEXTURE2D, "mip levels"),
            bad(op::CREATE_VIEW, "view range"),
            bad(op::CREATE_VIEW, "view range"),
            bad(op::CREATE_VIEW, "view type, range or format"),
            ExecError::UnsupportedFormat {
                op: op::CREATE_VIEW,
                format: 998,
            },
            bad(op::UPDATE_SUBRESOURCE, "texture subresource"),
        ]
    );
}

/// B8G8R8X8 textures: shaders read alpha as 1 whatever the stored byte (SRVs of the
/// texture's own format or UNKNOWN), while B8G8R8A8 reads the stored alpha.
#[test]
fn x8_shader_resource_views_read_alpha_one() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let texels = [10u8, 20, 30, 0].repeat(16 * 16); // BGRX with X = 0
    let create = |id, format| Cmd::CreateTexture2D {
        id,
        desc: tex_desc(format, 16, 16),
        row_pitch: 0,
        init: Data::Inline(&texels),
    };
    rig.exec_cmds(&[
        create(100, 88), // B8G8R8X8_UNORM
        create(101, DXGI_B8G8R8A8_UNORM),
        create(102, 92), // B8G8R8X8_TYPELESS
        view(110, ViewKind::ShaderResource, vdesc(100, 0, 4, 0, 0)),
        view(111, ViewKind::ShaderResource, vdesc(100, 88, 4, 0, 0)),
        view(112, ViewKind::ShaderResource, vdesc(101, 0, 4, 0, 0)),
        view(113, ViewKind::ShaderResource, vdesc(102, 93, 4, 0, 0)), // UNORM_SRGB
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    // sampled (r, g, b, a) lands in the RGBA8 target; presented as BGRA
    assert_eq!(sample(&mut rig, 110), ([10, 20, 30, 255], vec![]));
    assert_eq!(sample(&mut rig, 111), ([10, 20, 30, 255], vec![]));
    assert_eq!(sample(&mut rig, 112), ([10, 20, 30, 0], vec![]));
    let (srgb, errors) = sample(&mut rig, 113);
    assert_eq!((srgb[3], errors), (255, vec![]));
}

/// OBS's swap chain: a B8G8R8A8_UNORM render target (not typeless) rendered through a
/// B8G8R8A8_UNORM_SRGB RTV, as DXGI allows for swap chain buffers.
#[test]
fn srgb_render_target_views_of_plain_8bit_targets() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    rig.exec_cmds(&[
        texture(100, DXGI_B8G8R8A8_UNORM, 16, 1, 1),
        view(101, ViewKind::RenderTarget, vdesc(100, 91, 4, 0, 0)), // B8G8R8A8_UNORM_SRGB
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    draw_into(&mut rig, 101, 16.0);
    let px = present(&mut rig, 100).px(8, 8);
    assert!(
        px[..3].iter().all(|&v| is_srgb_0_2(v)) && px[3] == 255,
        "{px:?}"
    );
}

/// Textures start without pixel-format-view usage (it costs lossless compression); views
/// in the format's sRGB twin and swizzled views keep it. The first view in another layout
/// recreates the texture with it, once: contents are kept, and views made earlier, SRVs
/// bound in the open pass and later views all use the new texture.
#[test]
fn first_format_view_upgrades_the_texture_once_and_repoints_everything() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    rig.exec_cmds(&[
        texture(100, 27, 16, 1, 1), // R8G8B8A8_TYPELESS
        view(102, ViewKind::ShaderResource, vdesc(100, 28, 4, 0, 0)), // R8G8B8A8_UNORM
        view(104, ViewKind::RenderTarget, vdesc(100, 28, 4, 0, 0)),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    draw_into(&mut rig, 104, 16.0);
    assert_eq!(present(&mut rig, 100).px(8, 8), [51, 51, 51, 255]);
    // an sRGB SRV (R8G8B8A8_UNORM_SRGB) is a view of the same layout
    rig.exec_cmds(&[view(105, ViewKind::ShaderResource, vdesc(100, 29, 4, 0, 0))]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.stats().texture_upgrades, 0, "same-layout views");

    // The UINT SRV is created inside a pass that has 102 bound: the upgrade copies the
    // texture (51s), and the draw samples the new texture through the re-pointed 102.
    let vbs = [VertexBuffer {
        buffer: UV_VB,
        stride: 24,
        offset: 0,
    }];
    let (srvs, samplers) = ([102], [POINT]);
    let ones = floats(&[1.0; 4]);
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
                ps: SAMPLING_PS,
                ..state()
            },
        },
        Cmd::SetViewports {
            viewports: List::Slice(&VIEWPORT),
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&vbs),
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Vertex,
            slot: 0,
            bytes: &ones,
        },
        Cmd::SetShaderResources {
            stage: ShaderStage::Pixel,
            start_slot: 0,
            views: List::Slice(&srvs),
        },
        Cmd::SetSamplers {
            stage: ShaderStage::Pixel,
            start_slot: 0,
            samplers: List::Slice(&samplers),
        },
        view(106, ViewKind::ShaderResource, vdesc(100, 30, 4, 0, 0)), // R8G8B8A8_UINT
        Cmd::Draw {
            vertex_count: 3,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        },
        Cmd::EndPass,
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.stats().texture_upgrades, 1);
    assert_eq!(present(&mut rig, RT).px(8, 8), [51, 51, 51, 255], "copied");

    // An sRGB RTV (no second upgrade) writes the new texture; the old UNORM SRV and RTV
    // see and write that same texture.
    rig.exec_cmds(&[view(101, ViewKind::RenderTarget, vdesc(100, 29, 4, 0, 0))]);
    draw_into(&mut rig, 101, 16.0);
    let encoded = present(&mut rig, 100).px(8, 8);
    assert!(encoded[..3].iter().all(|&v| is_srgb_0_2(v)), "{encoded:?}");
    assert_eq!(sample(&mut rig, 102), (encoded, vec![]), "old SRV");
    assert_eq!(
        sample(&mut rig, 105),
        ([51, 51, 51, 255], vec![]),
        "sRGB SRV"
    );
    draw_into(&mut rig, 104, 16.0);
    assert_eq!(
        present(&mut rig, 100).px(8, 8),
        [51, 51, 51, 255],
        "old RTV"
    );
    assert_eq!(rig.stats().texture_upgrades, 1);
}

/// A depth texture read through SRVs with D3D12 component mappings (protocol 1.11
/// `ViewSwizzle`). Metal makes no swizzled views of depth formats, so the mapping is
/// ignored: every depth SRV reads what Metal's depth sampling returns, (d, d, d, 1) (D3D's
/// default reads (d, 0, 0, 1); red, the component shaders read, is right either way;
/// (R, R, R, 1) is exact), with no error.
#[test]
fn depth_srvs_take_component_mappings() {
    vmmate_gpulock::gpu_test_guard!();
    use vmmate_gpucmd::Ext;
    use vmmate_gpucmd::cmd::swizzle as sw;
    let mut rig = rig();
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: 130,
            desc: Texture2DDesc {
                bind_flags: 0x40 | 0x8, // DEPTH_STENCIL | SHADER_RESOURCE
                ..tex_desc(39, 16, 16)  // R32_TYPELESS
            },
            row_pitch: 0,
            init: Data::None,
        },
        view(
            131,
            ViewKind::DepthStencil,
            ViewDesc {
                resource: 130,
                format: 40, // D32_FLOAT
                dimension: 3,
                ..Default::default()
            },
        ),
        Cmd::BeginPass {
            colors: List::Slice(&[]),
            depth: DepthAttachment {
                dsv: 131,
                depth_load: 1,
                clear_depth: 0.25,
                stencil_load: 0,
                clear_stencil: 0,
            },
        },
        Cmd::EndPass,
        view(132, ViewKind::ShaderResource, vdesc(130, 41, 4, 0, 0)),
    ]);
    // (each swizzle applies to the CreateView right after it)
    for (id, swizzle) in [
        (133, [sw::RED, sw::ONE, sw::ZERO, sw::ONE]),
        (134, [sw::RED, sw::RED, sw::RED, sw::ONE]),
    ] {
        rig.exec_cmds(&[Ext::ViewSwizzle { view: id, swizzle }]);
        rig.exec_cmds(&[view(id, ViewKind::ShaderResource, vdesc(130, 41, 4, 0, 0))]);
    }
    assert_eq!(rig.take_errors(), vec![]);
    // presented BGRA of the sampled (r, g, b, a)
    for srv in [132, 133, 134] {
        assert_eq!(
            sample(&mut rig, srv),
            ([64, 64, 64, 255], vec![]),
            "SRV {srv}"
        );
    }
}

/// ps_4_0: o0 = float4(t0.ld(0, 0)) / 255 with t0 a Texture2D<uint4> (a stencil view).
fn stencil_load_pixel_shader() -> Vec<u8> {
    let k = (1.0f32 / 255.0).to_bits();
    #[rustfmt::skip]
    let prog = program(vec![
        0x0000_0040, 0,
        0x0400_1858, 0x0010_7000, 0, 0x0000_4444,     // dcl_resource_texture2d (uint) t0
        0x0200_0068, 1,                               // dcl_temps 1
        0x0a00_002d, 0x0010_00f2, 0,                  // ld r0.xyzw,
        0x0000_4002, 0, 0, 0, 0,                      //   l(0, 0, 0, 0),
        0x0010_7e46, 0,                               //   t0.xyzw
        0x0500_0056, 0x0010_00f2, 0, 0x0010_0e46, 0,  // utof r0.xyzw, r0.xyzw
        0x0a00_0038, 0x0010_20f2, 0, 0x0010_0e46, 0,  // mul o0.xyzw, r0.xyzw,
        0x0000_4002, k, k, k, k,                      //   l(1/255, ...)
        0x0100_003e,
    ]);
    container(&[
        (
            b"ISGN",
            signature(&[
                ("SV_Position", 0, SV_POSITION, 0, 0xf),
                ("COLOR", 0, 0, 1, 0xf),
            ]),
        ),
        (b"OSGN", signature(&[("SV_Target", 0, SV_TARGET, 0, 0xf)])),
        (b"SHDR", prog),
    ])
}

/// Stencil SRVs of depth + stencil textures (X24_TYPELESS_G8_UINT of R24G8_TYPELESS,
/// X32_TYPELESS_G8X24_UINT of R32G8X24_TYPELESS): a uint load reads the stencil in green,
/// (0, s, 0, 1), whether the view was made before the stencil was written or after (the
/// texture's pixel-format-view upgrade copies both aspects); the depth SRV of the same
/// texture still reads depth, and a stencil format is no depth stencil view format. Each
/// stencil texture gets pixel-format-view usage once (one upgrade); a texture with only depth
/// views keeps its creation usage (lossless compression).
#[test]
fn stencil_srvs_of_depth_textures_read_stencil_in_green() {
    vmmate_gpulock::gpu_test_guard!();
    const STENCIL_PS: u32 = 150;
    let mut rig = rig();
    let ps = stencil_load_pixel_shader();
    rig.exec_cmds(&[Cmd::CreateShader {
        id: STENCIL_PS,
        stage: ShaderStage::Pixel,
        dxbc: Data::Inline(&ps),
    }]);
    // (typeless, DSV format, stencil SRV format, depth SRV format)
    for (n, (typeless, dsv_format, stencil_format, depth_format)) in
        [(44, 45, 47, 46), (19, 20, 22, 21)].into_iter().enumerate()
    {
        for view_first in [true, false] {
            let base = 160 + 10 * (2 * n as u32 + u32::from(view_first));
            let (tex, dsv, srv, depth_srv) = (base, base + 1, base + 2, base + 3);
            let stencil_value = 0x30 + (base - 160) as u8;
            let upgrades = rig.stats().texture_upgrades;
            let srv_cmd = view(
                srv,
                ViewKind::ShaderResource,
                vdesc(tex, stencil_format, 4, 0, 0),
            );
            rig.exec_cmds(&[
                Cmd::CreateTexture2D {
                    id: tex,
                    desc: Texture2DDesc {
                        bind_flags: 0x40 | 0x8, // DEPTH_STENCIL | SHADER_RESOURCE
                        ..tex_desc(typeless, 16, 16)
                    },
                    row_pitch: 0,
                    init: Data::None,
                },
                view(
                    dsv,
                    ViewKind::DepthStencil,
                    ViewDesc {
                        resource: tex,
                        format: dsv_format,
                        dimension: 3,
                        ..Default::default()
                    },
                ),
            ]);
            if view_first {
                rig.exec_cmds(&[srv_cmd]);
            }
            rig.exec_cmds(&[
                Cmd::BeginPass {
                    colors: List::Slice(&[]),
                    depth: DepthAttachment {
                        dsv,
                        depth_load: 1,
                        clear_depth: 0.25,
                        stencil_load: 1,
                        clear_stencil: stencil_value,
                    },
                },
                Cmd::EndPass,
            ]);
            if !view_first {
                rig.exec_cmds(&[srv_cmd]);
            }
            rig.exec_cmds(&[view(
                depth_srv,
                ViewKind::ShaderResource,
                vdesc(tex, depth_format, 4, 0, 0),
            )]);
            assert_eq!(rig.take_errors(), vec![], "format {typeless}");
            // presented BGRA of (0, s, 0, 1) / 255: the swizzle gives an integer 1 in alpha
            assert_eq!(
                sample_with(&mut rig, STENCIL_PS, &[srv]),
                ([0, stencil_value, 0, 1], vec![]),
                "format {typeless}, view first {view_first}"
            );
            assert_eq!(
                sample(&mut rig, depth_srv),
                ([64, 64, 64, 255], vec![]),
                "format {typeless}, view first {view_first}"
            );
            assert_eq!(
                rig.stats().texture_upgrades,
                upgrades + 1,
                "one upgrade per stencil texture: format {typeless}, view first {view_first}"
            );
        }
        // depth views only: no upgrade
        let (tex, dsv, depth_srv) = (
            240 + 10 * n as u32,
            241 + 10 * n as u32,
            242 + 10 * n as u32,
        );
        let upgrades = rig.stats().texture_upgrades;
        rig.exec_cmds(&[
            Cmd::CreateTexture2D {
                id: tex,
                desc: Texture2DDesc {
                    bind_flags: 0x40 | 0x8,
                    ..tex_desc(typeless, 16, 16)
                },
                row_pitch: 0,
                init: Data::None,
            },
            view(
                dsv,
                ViewKind::DepthStencil,
                ViewDesc {
                    resource: tex,
                    format: dsv_format,
                    dimension: 3,
                    ..Default::default()
                },
            ),
            Cmd::BeginPass {
                colors: List::Slice(&[]),
                depth: DepthAttachment {
                    dsv,
                    depth_load: 1,
                    clear_depth: 0.25,
                    stencil_load: 1,
                    clear_stencil: 7,
                },
            },
            Cmd::EndPass,
            view(
                depth_srv,
                ViewKind::ShaderResource,
                vdesc(tex, depth_format, 4, 0, 0),
            ),
        ]);
        assert_eq!(rig.take_errors(), vec![], "depth-only format {typeless}");
        assert_eq!(
            sample(&mut rig, depth_srv),
            ([64, 64, 64, 255], vec![]),
            "depth-only format {typeless}"
        );
        assert_eq!(
            rig.stats().texture_upgrades,
            upgrades,
            "depth views upgrade nothing ({typeless})"
        );
        let bad = 220 + 10 * n as u32;
        rig.exec_cmds(&[
            texture(bad, typeless, 16, 1, 1),
            view(
                bad + 1,
                ViewKind::DepthStencil,
                ViewDesc {
                    resource: bad,
                    format: stencil_format,
                    dimension: 3,
                    ..Default::default()
                },
            ),
        ]);
        assert_eq!(
            rig.take_errors().len(),
            1,
            "stencil format of a DSV ({typeless})"
        );
    }
}

/// Stencil SRVs of multisampled depth + stencil textures (TEXTURE2DMS, dimension 6) are
/// refused for now: their texture2d_ms<uint> reads are not covered yet.
#[test]
fn stencil_srvs_of_multisampled_textures_are_refused() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    for (n, (typeless, stencil_format)) in [(44, 47), (19, 22)].into_iter().enumerate() {
        let tex = 300 + 10 * n as u32;
        rig.exec_cmds(&[
            Cmd::CreateTexture2D {
                id: tex,
                desc: Texture2DDesc {
                    bind_flags: 0x40 | 0x8, // DEPTH_STENCIL | SHADER_RESOURCE
                    sample_count: 4,
                    ..tex_desc(typeless, 16, 16)
                },
                row_pitch: 0,
                init: Data::None,
            },
            view(
                tex + 1,
                ViewKind::ShaderResource,
                vdesc(tex, stencil_format, 6, 0, 0),
            ),
        ]);
        let errors = rig.take_errors();
        assert!(
            matches!(
                errors.as_slice(),
                [ExecError::Unsupported {
                    what: "stencil views of multisampled textures",
                    ..
                }]
            ),
            "format {typeless}: {errors:?}"
        );
    }
}

/// perf-quickwins: a texture the CPU rewrites whole on every frame (SDL2's D3D9 streaming
/// textures: usage 0, a SYSTEMMEM copy uploaded each frame) is recreated without
/// GPU-optimised contents on its 4th whole upload; partial uploads, mips and render targets
/// never flip; the views keep reading the texture's current contents.
#[test]
fn cpu_rewritten_textures_go_linear() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let px16 = |v: u8| vec![v; 16 * 16 * 4];
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: 300,
            desc: Texture2DDesc {
                bind_flags: 0x8, // SHADER_RESOURCE only
                ..tex_desc(DXGI_R8G8B8A8_UNORM, 16, 16)
            },
            row_pitch: 0,
            init: Data::None,
        },
        view(301, ViewKind::ShaderResource, vdesc(300, 0, 4, 0, 0)),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let partial = Some(Box3 {
        right: 8,
        bottom: 8,
        back: 1,
        ..Default::default()
    });
    // partial uploads do not count
    for _ in 0..6 {
        let px = px16(9);
        rig.exec_cmds(&[Cmd::UpdateSubresource {
            id: 300,
            subresource: 0,
            dst_box: partial,
            row_pitch: 16 * 4,
            depth_pitch: 0,
            data: Data::Inline(&px),
        }]);
    }
    assert_eq!(rig.stats().texture_linear_flips, 0);
    for (i, v) in [10u8, 20, 30, 40, 50].into_iter().enumerate() {
        let px = px16(v);
        rig.exec_cmds(&[Cmd::UpdateSubresource {
            id: 300,
            subresource: 0,
            dst_box: None,
            row_pitch: 0,
            depth_pitch: 0,
            data: Data::Inline(&px),
        }]);
        assert_eq!(rig.take_errors(), vec![]);
        let flips = rig.stats().texture_linear_flips;
        assert_eq!(flips, u64::from(i >= 3), "after upload {}", i + 1);
        assert_eq!(
            sample(&mut rig, 301),
            ([v, v, v, v], vec![]),
            "upload {}",
            i + 1
        );
    }

    // a render target (bind RT) never flips
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: 310,
            desc: tex_desc(DXGI_R8G8B8A8_UNORM, 16, 16),
            row_pitch: 0,
            init: Data::None,
        },
        view(311, ViewKind::ShaderResource, vdesc(310, 0, 4, 0, 0)),
    ]);
    for v in [1u8, 2, 3, 4, 5, 6] {
        let px = px16(v);
        rig.exec_cmds(&[Cmd::UpdateSubresource {
            id: 310,
            subresource: 0,
            dst_box: None,
            row_pitch: 0,
            depth_pitch: 0,
            data: Data::Inline(&px),
        }]);
    }
    assert_eq!(rig.stats().texture_linear_flips, 1);
    assert_eq!(sample(&mut rig, 311), ([6, 6, 6, 6], vec![]));

    // DYNAMIC + CPU write: linear from the start (no flip needed), uploads still land
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: 320,
            desc: Texture2DDesc {
                bind_flags: 0x8,
                usage: 2,
                cpu_access: 0x10000,
                ..tex_desc(DXGI_R8G8B8A8_UNORM, 16, 16)
            },
            row_pitch: 0,
            init: Data::None,
        },
        view(321, ViewKind::ShaderResource, vdesc(320, 0, 4, 0, 0)),
    ]);
    let px = px16(77);
    rig.exec_cmds(&[Cmd::UpdateSubresource {
        id: 320,
        subresource: 0,
        dst_box: None,
        row_pitch: 0,
        depth_pitch: 0,
        data: Data::Inline(&px),
    }]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(sample(&mut rig, 321), ([77, 77, 77, 77], vec![]));
    assert_eq!(rig.stats().texture_linear_flips, 1);
}

/// A8_UNORM shader resource views and border colours (vmmate-d3d `VMMATE_D3D_A8_R8`).
/// With the switch on an A8 texture is stored as R8 and its SRV is an A8Unorm view
/// of the R8 texture; with `=0` the texture is a native A8Unorm one. Both arms must sample
/// the texel's alpha inside the texture and the border's alpha outside it for each of Metal's
/// presets: transparent black 0, opaque black 1, opaque white 1 (a (0, 0, 0, r) swizzle of the R8
/// texture would give opaque black alpha 0). RGB is printed, not checked. Every reading of both
/// arms is printed and recorded and the test fails once at the end, so one arm's miss never hides
/// the other's. Opaque black reads alpha 0 on both arms on Apple GPUs (the M2, 2026-11-12, plain
/// and array views; D3D11 wants 1): a known defect of main, docs/designs/d3d11-a8.md "Border
/// colours on Apple GPUs". With the border remap off those readings are recorded and the two
/// arms must agree with each other instead of reading 1; with it on
/// ([`a8_border_remap_reads_opaque_black_alpha_one_on_a8_views`]) they must read 1.
#[test]
fn a8_views_take_texel_and_border_alpha_as_native_a8() {
    vmmate_gpulock::gpu_test_guard!();
    a8_border_readings(false);
}

/// The A8 border remap (`VMMATE_A8_BORDER=1`, forced on through the executor's test knob):
/// opaque black reads alpha 255 on both arms, plain and array views, and every other reading
/// (texels, mips, slices, transparent black, opaque white) is the one the remap-off test takes.
/// No draw here pairs a sampler with a non-A8 texture, so no conflict is counted.
#[test]
fn a8_border_remap_reads_opaque_black_alpha_one_on_a8_views() {
    vmmate_gpulock::gpu_test_guard!();
    a8_border_readings(true);
}

/// [`a8_views_take_texel_and_border_alpha_as_native_a8`] with the border remap `remap` (the
/// executor's test knob, set before any border sampler is created).
fn a8_border_readings(remap: bool) {
    const A8_UNORM: u32 = 65;
    const R8_UNORM: u32 = 61;
    const OUT_VB: u32 = 900;
    const IN_VB: u32 = 901;
    let mut rig = rig();
    rig.exec.force_a8_border_remap(remap);
    eprintln!("A8 border remap {}", if remap { "on" } else { "off" });
    let mut misses: Vec<String> = Vec::new();
    // (arm, what, alpha) of the opaque black border readings (the known defect above)
    let mut known: Vec<(&str, String, u8)> = Vec::new();
    let check = |misses: &mut Vec<String>, what: String, got: u8, want: u8, px: [u8; 4]| {
        eprintln!("{what}: alpha {got} (want {want}), BGRA {px:?}");
        if got != want {
            misses.push(format!("{what}: alpha {got}, want {want} (BGRA {px:?})"));
        }
    };
    // COLOR.xy is the texture coordinate: (1.5, 1.5) is past the edge, (0.5, 0.5) the centre
    #[rustfmt::skip]
    let uv = |u: f32| {
        floats(&[
            -0.5, -0.5,  u, u, 0.0, 1.0,
             0.0,  0.5,  u, u, 0.0, 1.0,
             0.5, -0.5,  u, u, 0.0, 1.0,
        ])
    };
    let (out_uv, in_uv) = (uv(1.5), uv(0.5));
    let texels = [0x80u8; 16 * 16];
    rig.exec_cmds(&[
        Cmd::CreateBuffer {
            id: OUT_VB,
            desc: BufferDesc {
                size: out_uv.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&out_uv),
        },
        Cmd::CreateBuffer {
            id: IN_VB,
            desc: BufferDesc {
                size: in_uv.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&in_uv),
        },
    ]);
    // presets: D3D border colour -> the alpha D3D (and a native A8 texture) samples
    let presets = [
        (910, [0.0, 0.0, 0.0, 0.0], 0u8),
        (911, [0.0, 0.0, 0.0, 1.0], 255),
        (912, [1.0, 1.0, 1.0, 1.0], 255),
    ];
    for &(id, border, _) in &presets {
        rig.exec_cmds(&[Cmd::CreateSampler {
            id,
            desc: SamplerDesc {
                border,
                ..sampler_desc(0, 4) // point, CLAMP_TO_BORDER
            },
        }]);
    }
    assert_eq!(rig.take_errors(), vec![]);
    let draw_ps = |rig: &mut Rig, ps: u32, vb: u32, sampler: u32, srv: u32| {
        let vbs = [VertexBuffer {
            buffer: vb,
            stride: 24,
            offset: 0,
        }];
        let ones = floats(&[1.0; 4]);
        let before = rig.frames.len();
        rig.exec_cmds(&[
            Cmd::BeginPass {
                colors: List::Slice(&COLORS),
                depth: DepthAttachment::default(),
            },
            Cmd::SetState {
                state: PipelineState { ps, ..state() },
            },
            Cmd::SetViewports {
                viewports: List::Slice(&VIEWPORT),
            },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vbs),
            },
            Cmd::SetConstantBytes {
                stage: ShaderStage::Vertex,
                slot: 0,
                bytes: &ones,
            },
            Cmd::SetShaderResources {
                stage: ShaderStage::Pixel,
                start_slot: 0,
                views: List::Slice(&[srv]),
            },
            Cmd::SetSamplers {
                stage: ShaderStage::Pixel,
                start_slot: 0,
                samplers: List::Slice(&[sampler]),
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::EndPass,
            Cmd::Present {
                texture: RT,
                hwnd: HWND,
                sync_interval: 0,
                flags: 0,
            },
        ]);
        let errors = rig.take_errors();
        let px = rig.frames.get(before).map_or([0; 4], |f| f.px(8, 8));
        (px, errors)
    };
    let draw = |rig: &mut Rig, vb: u32, sampler: u32, srv: u32| {
        draw_ps(rig, SAMPLING_PS, vb, sampler, srv)
    };
    // (texture, SRV): the =0 arm (native A8) and the switch-on arm (R8 storage, A8 view)
    for (arm, tex, srv, stored) in [("=0", 920, 921, A8_UNORM), ("on", 922, 923, R8_UNORM)] {
        rig.exec_cmds(&[
            Cmd::CreateTexture2D {
                id: tex,
                desc: Texture2DDesc {
                    bind_flags: 0x8, // SHADER_RESOURCE
                    ..tex_desc(stored, 16, 16)
                },
                row_pitch: 0,
                init: Data::Inline(&texels),
            },
            view(srv, ViewKind::ShaderResource, vdesc(tex, A8_UNORM, 4, 0, 0)),
        ]);
        let errors = rig.take_errors();
        if !errors.is_empty() {
            eprintln!("{arm}: A8 view of the {stored} texture refused: {errors:?}");
            misses.push(format!(
                "{arm}: A8 view of the {stored} texture: {errors:?}"
            ));
            continue;
        }
        let (inside, errors) = draw(&mut rig, IN_VB, presets[0].0, srv);
        check(
            &mut misses,
            format!("{arm}: texel {errors:?}"),
            inside[3],
            0x80,
            inside,
        );
        for &(sampler, border, alpha) in &presets {
            let (px, errors) = draw(&mut rig, OUT_VB, sampler, srv);
            if sampler == presets[1].0 && errors.is_empty() && !remap {
                eprintln!(
                    "{arm}: border {border:?}: alpha {} (D3D11 wants {alpha}; known defect), BGRA {px:?}",
                    px[3]
                );
                known.push((arm, format!("border {border:?}"), px[3]));
                continue;
            }
            check(
                &mut misses,
                format!("{arm}: border {border:?} {errors:?}"),
                px[3],
                alpha,
                px,
            );
        }
    }
    // View ranges: an 8x8 A8 texture with 2 mips and 2 slices, each subresource its own alpha
    // (subresource = mip + slice * 2). A 2D view of mip 1 reads slice 0's mip 1, 2D-array views
    // of slice 1 (one slice, through a texture2darray shader with COLOR.z = 0) read its mip 0
    // or mip 1, and the border of a one-mip array view is still opaque black's alpha.
    const ARRAY_PS: u32 = 902;
    #[rustfmt::skip]
    let array_ps = container(&[
        (
            b"ISGN",
            signature(&[
                ("SV_Position", 0, SV_POSITION, 0, 0xf),
                ("COLOR", 0, 0, 1, 0xf),
            ]),
        ),
        (b"OSGN", signature(&[("SV_Target", 0, SV_TARGET, 0, 0xf)])),
        (
            b"SHDR",
            program(vec![
                0x0000_0040, 0,
                0x0300_005a, 0x0010_6000, 0,                       // dcl_sampler s0
                0x0400_4058, 0x0010_7000, 0, 0x0000_5555,          // dcl_resource_texture2darray t0
                0x0900_0045, 0x0010_20f2, 0, 0x0010_1246, 1,       // sample o0, v1.xyzx,
                0x0010_7e46, 0, 0x0010_6000, 0,                    //   t0.xyzw, s0
                0x0100_003e,
            ]),
        ),
    ]);
    rig.exec_cmds(&[Cmd::CreateShader {
        id: ARRAY_PS,
        stage: ShaderStage::Pixel,
        dxbc: Data::Inline(&array_ps),
    }]);
    assert_eq!(rig.take_errors(), vec![]);
    let alpha_of = |sub: u32| 0x10 * (sub as u8 + 1);
    for (arm, tex, stored) in [("=0", 930, A8_UNORM), ("on", 940, R8_UNORM)] {
        let data: Vec<Vec<u8>> = (0..4u32)
            .map(|sub| {
                let n = if sub % 2 == 0 { 8 } else { 4 };
                vec![alpha_of(sub); n * n]
            })
            .collect();
        let mut cmds = vec![Cmd::CreateTexture2D {
            id: tex,
            desc: Texture2DDesc {
                mip_levels: 2,
                array_size: 2,
                bind_flags: 0x8, // SHADER_RESOURCE
                ..tex_desc(stored, 8, 8)
            },
            row_pitch: 0,
            init: Data::None,
        }];
        for (sub, d) in data.iter().enumerate() {
            cmds.push(Cmd::UpdateSubresource {
                id: tex,
                subresource: sub as u32,
                dst_box: None,
                row_pitch: 0,
                depth_pitch: 0,
                data: Data::Inline(d),
            });
        }
        let array_view = |id, mip| {
            view(
                id,
                ViewKind::ShaderResource,
                ViewDesc {
                    slices: 1,
                    ..vdesc(tex, A8_UNORM, 5, mip, 1)
                },
            )
        };
        cmds.extend([
            view(
                tex + 1,
                ViewKind::ShaderResource,
                vdesc(tex, A8_UNORM, 4, 1, 0),
            ),
            array_view(tex + 2, 0),
            array_view(tex + 3, 1),
        ]);
        rig.exec_cmds(&cmds);
        let errors = rig.take_errors();
        if !errors.is_empty() {
            eprintln!("{arm}: views of the 2x2 {stored} texture refused: {errors:?}");
            misses.push(format!(
                "{arm}: views of the 2x2 {stored} texture: {errors:?}"
            ));
            continue;
        }
        let (black, black_alpha) = (presets[1].0, presets[1].2);
        let reads = [
            (
                SAMPLING_PS,
                IN_VB,
                tex + 1,
                alpha_of(1),
                "2D view, mip 1 of slice 0",
            ),
            (
                ARRAY_PS,
                IN_VB,
                tex + 2,
                alpha_of(2),
                "array view of slice 1, mip 0",
            ),
            (
                ARRAY_PS,
                IN_VB,
                tex + 3,
                alpha_of(3),
                "array view of slice 1, mip 1",
            ),
            (
                ARRAY_PS,
                OUT_VB,
                tex + 3,
                black_alpha,
                "the array view's opaque black border",
            ),
        ];
        for (ps, vb, srv, want, what) in reads {
            let (px, errors) = draw_ps(&mut rig, ps, vb, black, srv);
            if vb == OUT_VB && errors.is_empty() && !remap {
                eprintln!(
                    "{arm}: {what}: alpha {} (D3D11 wants {want}; known defect), BGRA {px:?}",
                    px[3]
                );
                known.push((arm, what.to_string(), px[3]));
                continue;
            }
            check(
                &mut misses,
                format!("{arm}: {what} {errors:?}"),
                px[3],
                want,
                px,
            );
        }
    }
    for (arm, what, alpha) in &known {
        if *arm != "=0" {
            continue;
        }
        if let Some((_, _, on)) = known.iter().find(|(a, w, _)| *a == "on" && w == what)
            && on != alpha
        {
            misses.push(format!(
                "{what}: alpha {alpha} on the =0 arm, {on} with the switch on: the arms differ"
            ));
        }
    }
    let conflicts = rig.stats().a8_border_conflicts;
    eprintln!("a8_border_conflicts {conflicts}");
    if conflicts != 0 {
        misses.push(format!("a8_border_conflicts {conflicts}, want 0"));
    }
    assert!(
        misses.is_empty(),
        "A8 view readings (remap {remap}):\n{}",
        misses.join("\n")
    );
}

/// One sampler slot read by an A8 view and an RGBA texture in the same pixel shader, with the
/// border remap on: the slot keeps the app's opaque black border, so the RGBA texture's border
/// reads RGB 0 (the twin would read 255), and `a8_border_conflicts` counts the draw. The A8
/// view's border alpha is printed (it keeps the known defect, alpha 0 on the M2). Inside the
/// textures both texels come through. Every reading is printed and the test fails once at the
/// end.
#[test]
fn a8_border_remap_keeps_the_apps_border_on_a_slot_shared_with_rgba() {
    vmmate_gpulock::gpu_test_guard!();
    const R8_UNORM: u32 = 61;
    const A8_UNORM: u32 = 65;
    const MIXED_PS: u32 = 950;
    const BLACK: u32 = 951;
    const A8_TEX: u32 = 952;
    const A8_SRV: u32 = 953;
    const RGBA_TEX: u32 = 954;
    const OUT_VB: u32 = 955;
    const IN_VB: u32 = 956;
    const RGBA_SRV: u32 = 957;
    let mut rig = rig();
    rig.exec.force_a8_border_remap(true);
    // ps_4_0: o0.xyz = t1.sample(s0, v1.xy).xyz; o0.w = t0.sample(s0, v1.xy).w
    #[rustfmt::skip]
    let mixed_ps = container(&[
        (
            b"ISGN",
            signature(&[
                ("SV_Position", 0, SV_POSITION, 0, 0xf),
                ("COLOR", 0, 0, 1, 0xf),
            ]),
        ),
        (b"OSGN", signature(&[("SV_Target", 0, SV_TARGET, 0, 0xf)])),
        (
            b"SHDR",
            program(vec![
                0x0000_0040, 0,
                0x0300_005a, 0x0010_6000, 0,                       // dcl_sampler s0
                0x0400_1858, 0x0010_7000, 0, 0x0000_5555,          // dcl_resource_texture2d t0
                0x0400_1858, 0x0010_7000, 1, 0x0000_5555,          // dcl_resource_texture2d t1
                0x0200_0068, 1,                                    // dcl_temps 1
                0x0900_0045, 0x0010_2072, 0, 0x0010_1046, 1,       // sample o0.xyz, v1.xyxx,
                0x0010_7e46, 1, 0x0010_6000, 0,                    //   t1.xyzw, s0
                0x0900_0045, 0x0010_00f2, 0, 0x0010_1046, 1,       // sample r0.xyzw, v1.xyxx,
                0x0010_7e46, 0, 0x0010_6000, 0,                    //   t0.xyzw, s0
                0x0500_0036, 0x0010_2082, 0, 0x0010_0ff6, 0,       // mov o0.w, r0.wwww
                0x0100_003e,
            ]),
        ),
    ]);
    #[rustfmt::skip]
    let uv = |u: f32| {
        floats(&[
            -0.5, -0.5,  u, u, 0.0, 1.0,
             0.0,  0.5,  u, u, 0.0, 1.0,
             0.5, -0.5,  u, u, 0.0, 1.0,
        ])
    };
    let (out_uv, in_uv) = (uv(1.5), uv(0.5));
    let a8_texels = [0x80u8; 16 * 16];
    let rgba_texels: Vec<u8> = [0x40u8, 0x60, 0xa0, 0xff].repeat(16 * 16);
    fn vb(id: u32, data: &[u8]) -> Cmd<'_> {
        Cmd::CreateBuffer {
            id,
            desc: BufferDesc {
                size: data.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(data),
        }
    }
    rig.exec_cmds(&[
        Cmd::CreateShader {
            id: MIXED_PS,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&mixed_ps),
        },
        Cmd::CreateSampler {
            id: BLACK,
            desc: SamplerDesc {
                border: [0.0, 0.0, 0.0, 1.0],
                ..sampler_desc(0, 4) // point, CLAMP_TO_BORDER
            },
        },
        Cmd::CreateTexture2D {
            id: A8_TEX,
            desc: Texture2DDesc {
                bind_flags: 0x8, // SHADER_RESOURCE
                ..tex_desc(R8_UNORM, 16, 16)
            },
            row_pitch: 0,
            init: Data::Inline(&a8_texels),
        },
        view(
            A8_SRV,
            ViewKind::ShaderResource,
            vdesc(A8_TEX, A8_UNORM, 4, 0, 0),
        ),
        Cmd::CreateTexture2D {
            id: RGBA_TEX,
            desc: Texture2DDesc {
                bind_flags: 0x8,
                ..tex_desc(DXGI_R8G8B8A8_UNORM, 16, 16)
            },
            row_pitch: 0,
            init: Data::Inline(&rgba_texels),
        },
        view(
            RGBA_SRV,
            ViewKind::ShaderResource,
            vdesc(RGBA_TEX, DXGI_R8G8B8A8_UNORM, 4, 0, 0),
        ),
        vb(OUT_VB, &out_uv),
        vb(IN_VB, &in_uv),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let mut misses: Vec<String> = Vec::new();
    let mut draw = |rig: &mut Rig, vb: u32, what: &str, want: [Option<u8>; 4]| {
        let vbs = [VertexBuffer {
            buffer: vb,
            stride: 24,
            offset: 0,
        }];
        let ones = floats(&[1.0; 4]);
        let before_conflicts = rig.stats().a8_border_conflicts;
        let before = rig.frames.len();
        rig.exec_cmds(&[
            Cmd::BeginPass {
                colors: List::Slice(&COLORS),
                depth: DepthAttachment::default(),
            },
            Cmd::SetState {
                state: PipelineState {
                    ps: MIXED_PS,
                    ..state()
                },
            },
            Cmd::SetViewports {
                viewports: List::Slice(&VIEWPORT),
            },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vbs),
            },
            Cmd::SetConstantBytes {
                stage: ShaderStage::Vertex,
                slot: 0,
                bytes: &ones,
            },
            Cmd::SetShaderResources {
                stage: ShaderStage::Pixel,
                start_slot: 0,
                views: List::Slice(&[A8_SRV, RGBA_SRV]),
            },
            Cmd::SetSamplers {
                stage: ShaderStage::Pixel,
                start_slot: 0,
                samplers: List::Slice(&[BLACK]),
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::EndPass,
            Cmd::Present {
                texture: RT,
                hwnd: HWND,
                sync_interval: 0,
                flags: 0,
            },
        ]);
        let errors = rig.take_errors();
        let px = rig.frames.get(before).map_or([0; 4], |f| f.px(8, 8));
        let conflicts = rig.stats().a8_border_conflicts - before_conflicts;
        eprintln!("{what}: BGRA {px:?}, a8_border_conflicts +{conflicts}, errors {errors:?}");
        let bad = !errors.is_empty()
            || px
                .iter()
                .zip(want)
                .any(|(&got, want)| want.is_some_and(|w| w != got))
            || conflicts != 1;
        if bad {
            misses.push(format!(
                "{what}: BGRA {px:?} (want {want:?}), a8_border_conflicts +{conflicts} (want 1), errors {errors:?}"
            ));
        }
    };
    // BGRA: the RGBA texel's blue, green, red, then the A8 texel's alpha
    draw(
        &mut rig,
        IN_VB,
        "texels",
        [Some(0xa0), Some(0x60), Some(0x40), Some(0x80)],
    );
    // the app's opaque black border on the RGBA texture: RGB 0; the A8 alpha is only printed
    draw(
        &mut rig,
        OUT_VB,
        "borders through the shared opaque black slot",
        [Some(0), Some(0), Some(0), None],
    );
    assert!(
        misses.is_empty(),
        "shared slot readings:\n{}",
        misses.join("\n")
    );
}
