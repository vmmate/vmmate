//! Lazy `Depth32Float` → `Depth32FloatStencil8` GPU integration tests (`VMMATE_GPU_LAZY_DEPTH=1`,
//! default off).
//!
//! Covers:
//! - Depth-only `D24_UNORM_S8_UINT` / `D32_FLOAT_S8X24_UINT` targets stay `Depth32Float` and
//!   render + read back identically to switch-off (while MSAA stays `Depth32FloatStencil8` in v1);
//! - First stencil draw mid-pass promotes to `Depth32FloatStencil8`, preserving prior rendered
//!   depth and tracked stencil clears bit-for-bit;
//! - Typeless `R24_UNORM_X8_TYPELESS` SRV sampling (plain + comparison sampler) stays
//!   `Depth32Float` and matches switch-off, and creating an `X24_TYPELESS_G8_UINT` stencil SRV
//!   promotes in one shot (`PIXEL_FORMAT_VIEW` included);
//! - `CopyResource`, partial `CopySubresourceRegion`, and 4x MSAA → 1x `ResolveSubresource`
//!   paths match switch-off byte-for-byte;
//! - Array-slice `ViewSpec` repointing and `CreateDSV -> Destroy(tex) -> stencil Draw` upgrade
//!   cleanly without errors.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::lazydepth::UpgradeReason;
use vmmate_gpucmd::{Any, Cmd, Data, Ext, List};
use vmmate_metal::PixelFormat;

const DXGI_D32_FLOAT_S8X24_UINT: u32 = 20;
const DXGI_R24G8_TYPELESS: u32 = 44;
const DXGI_D24_UNORM_S8_UINT: u32 = 45;
const DXGI_R24_UNORM_X8_TYPELESS: u32 = 46;
const DXGI_X24_TYPELESS_G8_UINT: u32 = 47;

const BIND_SRV: u32 = 0x08;
const BIND_DSV: u32 = 0x40;

const DVS: u32 = 100;
const DLAYOUT: u32 = 101;
const SAMPLE_PS: u32 = 102;
const CMP_PS: u32 = 103;
const POINT_SAMP: u32 = 104;
const CMP_SAMP: u32 = 105;
const UV_VB: u32 = 106;
const CMP_VB: u32 = 107;
const DS_TEX: u32 = 110;
const DS_DSV: u32 = 111;
const DS_SRV: u32 = 112;
const DS_STENCIL_SRV: u32 = 113;
const DS_TEX2: u32 = 114;
const DS_DSV2: u32 = 115;
const DS_MS: u32 = 116;
const DS_MS_DSV: u32 = 117;
const DS_32S8: u32 = 118;
const DS_ARRAY: u32 = 119;
const DS_ARRAY_DSV0: u32 = 120;
const DS_ARRAY_DSV1: u32 = 121;
const DEPTH_VB_FRONT: u32 = 130;
const DEPTH_VB_BACK: u32 = 131;
const DEPTH_VB_MID: u32 = 132;
const DSS_DEPTH_WRITE: u32 = 140;
const DSS_STENCIL_EQ_INCR: u32 = 141;
const DSS_STENCIL_EQ_KEEP: u32 = 142;

fn make_rig(lazy_depth: bool) -> Rig {
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    rig.exec.set_pass_churn(true, true, true);
    rig.exec.set_passopt(true);
    rig.exec.set_lazy_depth(lazy_depth);
    rig.heap.resize(1 << 16, 0);

    let dvs = depth_vertex_shader();
    let sample_ps = sampling_pixel_shader();
    let cmp_ps = compare_pixel_shader();

    // Full-screen clockwise triangle with float3 position (x, y, z) + float4 color (stride 28).
    let quad_z = |z: f32, r: f32, g: f32, b: f32| {
        floats(&[
            -1.0, -1.0, z, r, g, b, 1.0, //
            -1.0, 3.0, z, r, g, b, 1.0, //
            3.0, -1.0, z, r, g, b, 1.0,
        ])
    };
    let vb_front = quad_z(0.25, 1.0, 0.0, 0.0);
    let vb_back = quad_z(0.75, 0.0, 1.0, 0.0);
    let vb_mid = quad_z(0.50, 0.0, 0.0, 1.0);

    // UV triangle for sampling center (0.5, 0.5) using default VS (float2 pos + float4 color).
    #[rustfmt::skip]
    let uv_verts = floats(&[
        -1.0, -1.0, 0.5, 0.5, 0.0, 1.0,
        -1.0,  3.0, 0.5, 0.5, 0.0, 1.0,
         3.0, -1.0, 0.5, 0.5, 0.0, 1.0,
    ]);
    // Compare quads: left half ref=0.5 (0.5 <= 0.25 -> 0.0), right half ref=0.1 (0.1 <= 0.25 -> 1.0).
    #[rustfmt::skip]
    let cmp_verts = floats(&[
        // Left half: x in [-1, 0], ref = 0.5
        -1.0, -1.0, 0.5, 0.5, 0.5, 1.0,
        -1.0,  1.0, 0.5, 0.5, 0.5, 1.0,
         0.0,  1.0, 0.5, 0.5, 0.5, 1.0,
        -1.0, -1.0, 0.5, 0.5, 0.5, 1.0,
         0.0,  1.0, 0.5, 0.5, 0.5, 1.0,
         0.0, -1.0, 0.5, 0.5, 0.5, 1.0,
        // Right half: x in [0, 1], ref = 0.1
         0.0, -1.0, 0.5, 0.5, 0.1, 1.0,
         0.0,  1.0, 0.5, 0.5, 0.1, 1.0,
         1.0,  1.0, 0.5, 0.5, 0.1, 1.0,
         0.0, -1.0, 0.5, 0.5, 0.1, 1.0,
         1.0,  1.0, 0.5, 0.5, 0.1, 1.0,
         1.0, -1.0, 0.5, 0.5, 0.1, 1.0,
    ]);

    let cmp_samp = SamplerDesc {
        filter: 0x80, // COMPARISON_MIN_MAG_MIP_POINT
        address: [3; 3],
        max_anisotropy: 1,
        comparison: 4, // LESS_EQUAL
        max_lod: f32::MAX,
        ..Default::default()
    };

    let dss_depth = DepthStencilDesc {
        depth_enable: true,
        depth_write: true,
        depth_func: 2, // LESS
        stencil_enable: false,
        stencil_read_mask: 0xff,
        stencil_write_mask: 0xff,
        ..Default::default()
    };
    let face_eq_incr = StencilFace {
        fail: 1,       // KEEP
        depth_fail: 1, // KEEP
        pass: 4,       // INCR_SAT (mutates 0x2a -> 0x2b where both stencil & depth pass)
        func: 3,       // EQUAL
    };
    let dss_stencil_incr = DepthStencilDesc {
        depth_enable: true,
        depth_write: true,
        depth_func: 4, // LESS_EQUAL
        stencil_enable: true,
        stencil_read_mask: 0xff,
        stencil_write_mask: 0xff,
        front: face_eq_incr,
        back: face_eq_incr,
    };
    let face_eq_keep = StencilFace {
        fail: 1,
        depth_fail: 1,
        pass: 1,
        func: 3, // EQUAL
    };
    let dss_stencil_keep = DepthStencilDesc {
        depth_enable: false,
        depth_write: false,
        depth_func: 8, // ALWAYS
        stencil_enable: true,
        stencil_read_mask: 0xff,
        stencil_write_mask: 0x00,
        front: face_eq_keep,
        back: face_eq_keep,
    };

    rig.exec_cmds(&[
        Cmd::CreateShader {
            id: DVS,
            stage: ShaderStage::Vertex,
            dxbc: Data::Inline(&dvs),
        },
        Cmd::CreateInputLayout {
            id: DLAYOUT,
            elements: List::Slice(&ELEMENTS3),
            signature: Data::Inline(&dvs),
        },
        Cmd::CreateShader {
            id: SAMPLE_PS,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&sample_ps),
        },
        Cmd::CreateShader {
            id: CMP_PS,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&cmp_ps),
        },
        Cmd::CreateSampler {
            id: POINT_SAMP,
            desc: sampler_desc(0, 3),
        },
        Cmd::CreateSampler {
            id: CMP_SAMP,
            desc: cmp_samp,
        },
        Cmd::CreateBuffer {
            id: UV_VB,
            desc: BufferDesc {
                size: uv_verts.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&uv_verts),
        },
        Cmd::CreateBuffer {
            id: CMP_VB,
            desc: BufferDesc {
                size: cmp_verts.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&cmp_verts),
        },
        Cmd::CreateBuffer {
            id: DEPTH_VB_FRONT,
            desc: BufferDesc {
                size: vb_front.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&vb_front),
        },
        Cmd::CreateBuffer {
            id: DEPTH_VB_BACK,
            desc: BufferDesc {
                size: vb_back.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&vb_back),
        },
        Cmd::CreateBuffer {
            id: DEPTH_VB_MID,
            desc: BufferDesc {
                size: vb_mid.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&vb_mid),
        },
        Cmd::CreateDepthStencilState {
            id: DSS_DEPTH_WRITE,
            desc: dss_depth,
        },
        Cmd::CreateDepthStencilState {
            id: DSS_STENCIL_EQ_INCR,
            desc: dss_stencil_incr,
        },
        Cmd::CreateDepthStencilState {
            id: DSS_STENCIL_EQ_KEEP,
            desc: dss_stencil_keep,
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

fn ds_tex_desc(format: u32, samples: u32, array_size: u32) -> Texture2DDesc {
    Texture2DDesc {
        width: SIZE,
        height: SIZE,
        mip_levels: 1,
        array_size,
        format,
        sample_count: samples,
        bind_flags: BIND_DSV | BIND_SRV,
        ..Default::default()
    }
}

fn dsv_desc(resource: u32, format: u32) -> ViewDesc {
    ViewDesc {
        resource,
        format,
        dimension: 3, // D3D11_DSV_DIMENSION_TEXTURE2D
        mip: 0,
        mip_levels: 1,
        first_slice: 0,
        slices: 1,
    }
}

fn depth_state(dss: u32) -> PipelineState {
    PipelineState {
        vs: DVS,
        ps: PS,
        input_layout: DLAYOUT,
        depth_stencil: dss,
        topology: 4,
        sample_mask: u32::MAX,
        ..Default::default()
    }
}

fn readback_bytes(rig: &mut Rig, resource: u32, subresource: u32, len: usize) -> Vec<u8> {
    rig.heap[..len].fill(0xcd);
    rig.exec_cmds(&[Any::Ext(Ext::Readback {
        resource,
        subresource,
        src_box: None,
        offset: 0,
        len: len as u64,
        row_pitch: 0,
        depth_pitch: 0,
    })]);
    assert_eq!(rig.take_errors(), vec![]);
    rig.heap[..len].to_vec()
}

fn present_rt(rig: &mut Rig) -> Vec<u8> {
    rig.exec_cmds(&[Cmd::Present {
        texture: RT,
        hwnd: HWND,
        sync_interval: 0,
        flags: 0,
    }]);
    assert_eq!(rig.take_errors(), vec![]);
    rig.frames.pop().expect("presented").pixels
}

#[test]
fn depth_only_d24s8_stays_depth32float_and_matches_off() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |lazy: bool| {
        let mut rig = make_rig(lazy);
        let zero_cb = floats(&[0.0, 0.0, 0.0, 0.0]);
        let clear_rt = [ColorAttachment {
            rtv: RTV,
            load: LoadAction::Clear,
            clear: [0.0, 0.0, 0.0, 1.0],
        }];
        let vb_front = [VertexBuffer {
            buffer: DEPTH_VB_FRONT,
            stride: 28,
            offset: 0,
        }];
        let vb_back = [VertexBuffer {
            buffer: DEPTH_VB_BACK,
            stride: 28,
            offset: 0,
        }];
        rig.exec_cmds(&[
            Cmd::CreateTexture2D {
                id: DS_TEX,
                desc: ds_tex_desc(DXGI_D24_UNORM_S8_UINT, 1, 1),
                row_pitch: 0,
                init: Data::None,
            },
            Cmd::CreateView {
                id: DS_DSV,
                kind: ViewKind::DepthStencil,
                desc: dsv_desc(DS_TEX, DXGI_D24_UNORM_S8_UINT),
            },
            // Also verify D32_FLOAT_S8X24_UINT stays Depth32Float and MSAA stays D32S8.
            Cmd::CreateTexture2D {
                id: DS_32S8,
                desc: ds_tex_desc(DXGI_D32_FLOAT_S8X24_UINT, 1, 1),
                row_pitch: 0,
                init: Data::None,
            },
            Cmd::CreateTexture2D {
                id: DS_MS,
                desc: Texture2DDesc {
                    bind_flags: BIND_DSV,
                    ..ds_tex_desc(DXGI_D24_UNORM_S8_UINT, 4, 1)
                },
                row_pitch: 0,
                init: Data::None,
            },
            Cmd::ClearDepthStencilView {
                dsv: DS_DSV,
                flags: 3, // DEPTH | STENCIL
                depth: 1.0,
                stencil: 0x3c,
            },
            Cmd::BeginPass {
                colors: List::Slice(&clear_rt),
                depth: DepthAttachment {
                    dsv: DS_DSV,
                    depth_load: 0,
                    stencil_load: 0,
                    clear_depth: 1.0,
                    clear_stencil: 0,
                },
            },
            Cmd::SetState {
                state: depth_state(DSS_DEPTH_WRITE),
            },
            Cmd::SetViewports {
                viewports: List::Slice(&VIEWPORT),
            },
            Cmd::SetConstantBytes {
                stage: ShaderStage::Pixel,
                slot: 0,
                bytes: &zero_cb,
            },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vb_front),
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vb_back),
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::EndPass,
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let color = present_rt(&mut rig);
        let d24_bytes = readback_bytes(&mut rig, DS_TEX, 0, (SIZE * SIZE * 4) as usize);
        let fmts = (
            rig.exec.texture_metal_format(DS_TEX),
            rig.exec.texture_metal_format(DS_32S8),
            rig.exec.texture_metal_format(DS_MS),
        );
        let stats = rig.exec.lazy_depth_stats();
        (color, d24_bytes, fmts, stats)
    };

    let (off_color, off_d24, off_fmts, off_stats) = run(false);
    let (on_color, on_d24, on_fmts, on_stats) = run(true);

    assert_eq!(
        off_fmts,
        (
            Some(PixelFormat::Depth32FloatStencil8),
            Some(PixelFormat::Depth32FloatStencil8),
            Some(PixelFormat::Depth32FloatStencil8),
        )
    );
    assert_eq!(off_stats.created, 0);

    assert_eq!(
        on_fmts,
        (
            Some(PixelFormat::Depth32Float),
            Some(PixelFormat::Depth32Float),
            Some(PixelFormat::Depth32FloatStencil8), // v1: samples == 1 only
        )
    );
    assert_eq!(on_stats.created, 2);
    assert_eq!(on_stats.total_upgraded(), 0);
    assert_eq!(on_color, off_color);
    assert_eq!(on_d24, off_d24);
}

#[test]
fn first_stencil_draw_mid_pass_upgrades_and_preserves_prior_depth_and_stencil_clear() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |lazy: bool| {
        let mut rig = make_rig(lazy);
        let zero_cb = floats(&[0.0, 0.0, 0.0, 0.0]);
        let clear_rt = [ColorAttachment {
            rtv: RTV,
            load: LoadAction::Clear,
            clear: [0.0, 0.0, 0.0, 1.0],
        }];
        let vb_front = [VertexBuffer {
            buffer: DEPTH_VB_FRONT,
            stride: 28,
            offset: 0,
        }];
        let vb_mid = [VertexBuffer {
            buffer: DEPTH_VB_MID,
            stride: 28,
            offset: 0,
        }];
        let left_vp = [Viewport {
            x: 0.0,
            y: 0.0,
            width: (SIZE / 2) as f32,
            height: SIZE as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];

        rig.exec_cmds(&[
            Cmd::CreateTexture2D {
                id: DS_TEX,
                desc: ds_tex_desc(DXGI_R24G8_TYPELESS, 1, 1),
                row_pitch: 0,
                init: Data::None,
            },
            Cmd::CreateView {
                id: DS_DSV,
                kind: ViewKind::DepthStencil,
                desc: dsv_desc(DS_TEX, DXGI_D24_UNORM_S8_UINT),
            },
            Cmd::BeginPass {
                colors: List::Slice(&clear_rt),
                depth: DepthAttachment {
                    dsv: DS_DSV,
                    depth_load: 1,   // Clear
                    stencil_load: 1, // Clear
                    clear_depth: 0.8,
                    clear_stencil: 0x2a,
                },
            },
            // Draw 1 (depth-only): write red at z = 0.25 on the left half.
            Cmd::SetState {
                state: depth_state(DSS_DEPTH_WRITE),
            },
            Cmd::SetViewports {
                viewports: List::Slice(&left_vp),
            },
            Cmd::SetConstantBytes {
                stage: ShaderStage::Pixel,
                slot: 0,
                bytes: &zero_cb,
            },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vb_front),
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let fmt_before = rig.exec.texture_metal_format(DS_TEX);

        // Draw 2 (same pass, stencil enabled): full viewport blue at z = 0.50, stencil EQUAL 0x2a
        // with INCR_SAT. On the right half stencil 0x2a == 0x2a and depth 0.50 <= 0.8 pass,
        // painting blue and incrementing stencil to 0x2b; on the left half depth fails
        // (0.50 > 0.25), preserving red and stencil 0x2a — proving both prior rendered depth and
        // the tracked stencil clear survived the mid-pass upgrade.
        rig.exec_cmds(&[
            Cmd::SetViewports {
                viewports: List::Slice(&VIEWPORT),
            },
            Cmd::SetDynamic {
                state: DynamicState {
                    blend_factor: [1.0; 4],
                    stencil_ref: 0x2a,
                },
            },
            Cmd::SetState {
                state: depth_state(DSS_STENCIL_EQ_INCR),
            },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vb_mid),
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::EndPass,
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let color = present_rt(&mut rig);
        let d24_bytes = readback_bytes(&mut rig, DS_TEX, 0, (SIZE * SIZE * 4) as usize);
        let fmt_after = rig.exec.texture_metal_format(DS_TEX);
        let stats = rig.exec.lazy_depth_stats();
        (color, d24_bytes, fmt_before, fmt_after, stats)
    };

    let (off_color, off_d24, _, _, _) = run(false);
    let (on_color, on_d24, fmt_before, fmt_after, stats) = run(true);

    assert_eq!(fmt_before, Some(PixelFormat::Depth32Float));
    assert_eq!(fmt_after, Some(PixelFormat::Depth32FloatStencil8));
    assert_eq!(stats.upgraded[UpgradeReason::StencilDraw as usize], 1);
    assert_eq!(on_color, off_color);
    assert_eq!(on_d24, off_d24);
    // Non-vacuous pixel & stencil checks: left center is red with stencil 0x2a, right center is
    // blue with stencil 0x2b (D24S8 high byte).
    let px = |buf: &[u8], x: u32, y: u32| {
        let i = ((y * SIZE + x) * 4) as usize;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    };
    assert_eq!(px(&on_color, SIZE / 4, SIZE / 2), [0, 0, 255, 255]);
    assert_eq!(px(&on_color, 3 * SIZE / 4, SIZE / 2), [255, 0, 0, 255]);
    assert_eq!(px(&on_d24, SIZE / 4, SIZE / 2)[3], 0x2a);
    assert_eq!(px(&on_d24, 3 * SIZE / 4, SIZE / 2)[3], 0x2b);
}

#[test]
fn typeless_depth_srv_and_compare_sampler_and_stencil_srv_match_off() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |lazy: bool| {
        let mut rig = make_rig(lazy);
        let zero_cb = floats(&[0.0, 0.0, 0.0, 0.0]);
        let one_cb = floats(&[1.0, 1.0, 1.0, 1.0]);
        let clear_rt = [ColorAttachment {
            rtv: RTV,
            load: LoadAction::Clear,
            clear: [0.0, 0.0, 0.0, 1.0],
        }];
        let vb_front = [VertexBuffer {
            buffer: DEPTH_VB_FRONT,
            stride: 28,
            offset: 0,
        }];
        let uv_vb = [VertexBuffer {
            buffer: UV_VB,
            stride: 24,
            offset: 0,
        }];
        let cmp_vb = [VertexBuffer {
            buffer: CMP_VB,
            stride: 24,
            offset: 0,
        }];
        let srvs = [DS_SRV];
        let point = [POINT_SAMP];
        let cmp = [CMP_SAMP];

        rig.exec_cmds(&[
            Cmd::CreateTexture2D {
                id: DS_TEX,
                desc: ds_tex_desc(DXGI_R24G8_TYPELESS, 1, 1),
                row_pitch: 0,
                init: Data::None,
            },
            Cmd::CreateView {
                id: DS_DSV,
                kind: ViewKind::DepthStencil,
                desc: dsv_desc(DS_TEX, DXGI_D24_UNORM_S8_UINT),
            },
            Cmd::CreateView {
                id: DS_SRV,
                kind: ViewKind::ShaderResource,
                desc: ViewDesc {
                    resource: DS_TEX,
                    format: DXGI_R24_UNORM_X8_TYPELESS,
                    dimension: 4, // TEXTURE2D
                    mip: 0,
                    mip_levels: 1,
                    first_slice: 0,
                    slices: 1,
                },
            },
            // Render depth = 0.25 into DS_TEX.
            Cmd::BeginPass {
                colors: List::Slice(&clear_rt),
                depth: DepthAttachment {
                    dsv: DS_DSV,
                    depth_load: 1,
                    stencil_load: 0,
                    clear_depth: 1.0,
                    clear_stencil: 0,
                },
            },
            Cmd::SetState {
                state: depth_state(DSS_DEPTH_WRITE),
            },
            Cmd::SetViewports {
                viewports: List::Slice(&VIEWPORT),
            },
            Cmd::SetConstantBytes {
                stage: ShaderStage::Pixel,
                slot: 0,
                bytes: &zero_cb,
            },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vb_front),
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::EndPass,
            // Stencil-only clear: elided into software tracking when lazy.
            Cmd::ClearDepthStencilView {
                dsv: DS_DSV,
                flags: 2, // STENCIL only
                depth: 0.0,
                stencil: 0x55,
            },
            // Pass 2: sample typeless depth SRV as float.
            Cmd::BeginPass {
                colors: List::Slice(&clear_rt),
                depth: DepthAttachment::default(),
            },
            Cmd::SetState {
                state: PipelineState {
                    ps: SAMPLE_PS,
                    ..state()
                },
            },
            Cmd::SetViewports {
                viewports: List::Slice(&VIEWPORT),
            },
            Cmd::SetConstantBytes {
                stage: ShaderStage::Vertex,
                slot: 0,
                bytes: &one_cb,
            },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&uv_vb),
            },
            Cmd::SetShaderResources {
                stage: ShaderStage::Pixel,
                start_slot: 0,
                views: List::Slice(&srvs),
            },
            Cmd::SetSamplers {
                stage: ShaderStage::Pixel,
                start_slot: 0,
                samplers: List::Slice(&point),
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::EndPass,
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let sample_px = present_rt(&mut rig);

        // Pass 3: comparison sample of typeless depth SRV.
        rig.exec_cmds(&[
            Cmd::BeginPass {
                colors: List::Slice(&clear_rt),
                depth: DepthAttachment::default(),
            },
            Cmd::SetState {
                state: PipelineState {
                    ps: CMP_PS,
                    ..state()
                },
            },
            Cmd::SetViewports {
                viewports: List::Slice(&VIEWPORT),
            },
            Cmd::SetConstantBytes {
                stage: ShaderStage::Vertex,
                slot: 0,
                bytes: &one_cb,
            },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&cmp_vb),
            },
            Cmd::SetShaderResources {
                stage: ShaderStage::Pixel,
                start_slot: 0,
                views: List::Slice(&srvs),
            },
            Cmd::SetSamplers {
                stage: ShaderStage::Pixel,
                start_slot: 0,
                samplers: List::Slice(&cmp),
            },
            Cmd::Draw {
                vertex_count: 12,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::EndPass,
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let cmp_px = present_rt(&mut rig);
        let fmt_before_stencil_srv = rig.exec.texture_metal_format(DS_TEX);
        let stats_before = rig.exec.lazy_depth_stats();

        // Now create stencil SRV (X24_TYPELESS_G8_UINT): promotes in one shot with PFV.
        rig.exec_cmds(&[Cmd::CreateView {
            id: DS_STENCIL_SRV,
            kind: ViewKind::ShaderResource,
            desc: ViewDesc {
                resource: DS_TEX,
                format: DXGI_X24_TYPELESS_G8_UINT,
                dimension: 4,
                mip: 0,
                mip_levels: 1,
                first_slice: 0,
                slices: 1,
            },
        }]);
        assert_eq!(rig.take_errors(), vec![]);
        let d24_after = readback_bytes(&mut rig, DS_TEX, 0, (SIZE * SIZE * 4) as usize);
        let fmt_after_stencil_srv = rig.exec.texture_metal_format(DS_TEX);
        let stats_after = rig.exec.lazy_depth_stats();
        let tex_upgrades = rig.stats().texture_upgrades;
        (
            sample_px,
            cmp_px,
            d24_after,
            fmt_before_stencil_srv,
            fmt_after_stencil_srv,
            stats_before,
            stats_after,
            tex_upgrades,
        )
    };

    let (off_s, off_c, off_d24, _, _, _, _, _) = run(false);
    let (on_s, on_c, on_d24, fmt_before, fmt_after, st_before, st_after, tex_upgrades) = run(true);

    assert_eq!(fmt_before, Some(PixelFormat::Depth32Float));
    assert_eq!(st_before.stencil_clears_elided, 1);
    assert_eq!(st_before.total_upgraded(), 0);
    assert_eq!(fmt_after, Some(PixelFormat::Depth32FloatStencil8));
    assert_eq!(st_after.upgraded[UpgradeReason::StencilSrv as usize], 1);
    assert_eq!(tex_upgrades, 0, "stencil SRV promotes with PFV in one shot");
    assert_eq!(on_s, off_s);
    assert_eq!(on_c, off_c);
    assert_eq!(on_d24, off_d24);
}

#[test]
fn copy_and_msaa_resolve_paths_match_off() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |lazy: bool| {
        let mut rig = make_rig(lazy);
        let zero_cb = floats(&[0.0, 0.0, 0.0, 0.0]);
        let clear_rt = [ColorAttachment {
            rtv: RTV,
            load: LoadAction::Clear,
            clear: [0.0, 0.0, 0.0, 1.0],
        }];
        let vb_front = [VertexBuffer {
            buffer: DEPTH_VB_FRONT,
            stride: 28,
            offset: 0,
        }];

        rig.exec_cmds(&[
            Cmd::CreateTexture2D {
                id: DS_TEX,
                desc: ds_tex_desc(DXGI_D24_UNORM_S8_UINT, 1, 1),
                row_pitch: 0,
                init: Data::None,
            },
            Cmd::CreateView {
                id: DS_DSV,
                kind: ViewKind::DepthStencil,
                desc: dsv_desc(DS_TEX, DXGI_D24_UNORM_S8_UINT),
            },
            Cmd::CreateTexture2D {
                id: DS_TEX2,
                desc: ds_tex_desc(DXGI_D24_UNORM_S8_UINT, 1, 1),
                row_pitch: 0,
                init: Data::None,
            },
            Cmd::CreateView {
                id: DS_DSV2,
                kind: ViewKind::DepthStencil,
                desc: dsv_desc(DS_TEX2, DXGI_D24_UNORM_S8_UINT),
            },
            Cmd::BeginPass {
                colors: List::Slice(&clear_rt),
                depth: DepthAttachment {
                    dsv: DS_DSV,
                    depth_load: 1,
                    stencil_load: 1,
                    clear_depth: 1.0,
                    clear_stencil: 0x44,
                },
            },
            Cmd::SetState {
                state: depth_state(DSS_DEPTH_WRITE),
            },
            Cmd::SetViewports {
                viewports: List::Slice(&VIEWPORT),
            },
            Cmd::SetConstantBytes {
                stage: ShaderStage::Pixel,
                slot: 0,
                bytes: &zero_cb,
            },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vb_front),
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::EndPass,
        ]);
        // (a) Lazy -> lazy whole CopyResource stays Depth32Float and propagates stencil 0x44.
        rig.exec_cmds(&[Any::Ext(Ext::CopyResource {
            dst: DS_TEX2,
            src: DS_TEX,
        })]);
        assert_eq!(rig.take_errors(), vec![]);
        let copy_whole_bytes = readback_bytes(&mut rig, DS_TEX2, 0, (SIZE * SIZE * 4) as usize);
        let fmt_after_whole = (
            rig.exec.texture_metal_format(DS_TEX),
            rig.exec.texture_metal_format(DS_TEX2),
        );

        // (b) Partial-box CopySubresourceRegion with differing stencil values promotes cleanly.
        rig.exec_cmds(&[
            Any::Core(Cmd::ClearDepthStencilView {
                dsv: DS_DSV2,
                flags: 3,
                depth: 0.9,
                stencil: 0x11,
            }),
            Any::Ext(Ext::CopySubresourceRegion {
                dst: DS_TEX2,
                dst_subresource: 0,
                dst_x: 0,
                dst_y: 0,
                dst_z: 0,
                src: DS_TEX,
                src_subresource: 0,
                src_box: Some(Box3 {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: SIZE / 2,
                    bottom: SIZE,
                    back: 1,
                }),
            }),
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let copy_part_bytes = readback_bytes(&mut rig, DS_TEX2, 0, (SIZE * SIZE * 4) as usize);

        // (c) 4x MSAA D24S8 -> 1x lazy D24S8 ResolveSubresource promotes destination & matches.
        rig.exec_cmds(&[
            Any::Core(Cmd::CreateTexture2D {
                id: DS_MS,
                desc: Texture2DDesc {
                    bind_flags: BIND_DSV,
                    ..ds_tex_desc(DXGI_D24_UNORM_S8_UINT, 4, 1)
                },
                row_pitch: 0,
                init: Data::None,
            }),
            Any::Core(Cmd::CreateView {
                id: DS_MS_DSV,
                kind: ViewKind::DepthStencil,
                desc: ViewDesc {
                    resource: DS_MS,
                    format: DXGI_D24_UNORM_S8_UINT,
                    dimension: 5, // D3D11_DSV_DIMENSION_TEXTURE2DMS
                    mip: 0,
                    mip_levels: 1,
                    first_slice: 0,
                    slices: 1,
                },
            }),
            Any::Core(Cmd::CreateTexture2D {
                id: DS_32S8,
                desc: ds_tex_desc(DXGI_D24_UNORM_S8_UINT, 1, 1),
                row_pitch: 0,
                init: Data::None,
            }),
            Any::Core(Cmd::ClearDepthStencilView {
                dsv: DS_MS_DSV,
                flags: 3,
                depth: 0.3,
                stencil: 0x66,
            }),
            Any::Ext(Ext::ResolveSubresource {
                dst: DS_32S8,
                dst_subresource: 0,
                src: DS_MS,
                src_subresource: 0,
                format: DXGI_D24_UNORM_S8_UINT,
            }),
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let resolved_bytes = readback_bytes(&mut rig, DS_32S8, 0, (SIZE * SIZE * 4) as usize);
        let stats = rig.exec.lazy_depth_stats();
        (
            copy_whole_bytes,
            copy_part_bytes,
            resolved_bytes,
            fmt_after_whole,
            stats,
        )
    };

    let (off_whole, off_part, off_res, _, _) = run(false);
    let (on_whole, on_part, on_res, fmt_after_whole, stats) = run(true);

    assert_eq!(
        fmt_after_whole,
        (
            Some(PixelFormat::Depth32Float),
            Some(PixelFormat::Depth32Float),
        )
    );
    assert_eq!(stats.upgraded[UpgradeReason::Copy as usize], 2);
    assert_eq!(stats.upgraded[UpgradeReason::Resolve as usize], 1);
    assert_eq!(on_whole, off_whole);
    assert_eq!(on_part, off_part);
    assert_eq!(on_res, off_res);
}

#[test]
fn sub_slice_dsv_and_destroyed_tex_with_live_dsv_upgrade_cleanly() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |lazy: bool| {
        let mut rig = make_rig(lazy);
        let zero_cb = floats(&[0.0, 0.0, 0.0, 0.0]);
        let clear_rt = [ColorAttachment {
            rtv: RTV,
            load: LoadAction::Clear,
            clear: [0.0, 0.0, 0.0, 1.0],
        }];
        let vb_front = [VertexBuffer {
            buffer: DEPTH_VB_FRONT,
            stride: 28,
            offset: 0,
        }];
        rig.exec_cmds(&[
            Cmd::CreateTexture2D {
                id: DS_ARRAY,
                desc: ds_tex_desc(DXGI_R24G8_TYPELESS, 1, 2),
                row_pitch: 0,
                init: Data::None,
            },
            Cmd::CreateView {
                id: DS_ARRAY_DSV0,
                kind: ViewKind::DepthStencil,
                desc: ViewDesc {
                    resource: DS_ARRAY,
                    format: DXGI_D24_UNORM_S8_UINT,
                    dimension: 4, // D3D11_DSV_DIMENSION_TEXTURE2DARRAY
                    mip: 0,
                    mip_levels: 1,
                    first_slice: 0,
                    slices: 1,
                },
            },
            Cmd::CreateView {
                id: DS_ARRAY_DSV1,
                kind: ViewKind::DepthStencil,
                desc: ViewDesc {
                    resource: DS_ARRAY,
                    format: DXGI_D24_UNORM_S8_UINT,
                    dimension: 4,
                    mip: 0,
                    mip_levels: 1,
                    first_slice: 1,
                    slices: 1,
                },
            },
            Cmd::ClearDepthStencilView {
                dsv: DS_ARRAY_DSV0,
                flags: 3,
                depth: 1.0,
                stencil: 0x11,
            },
            Cmd::ClearDepthStencilView {
                dsv: DS_ARRAY_DSV1,
                flags: 3,
                depth: 1.0,
                stencil: 0x22,
            },
            // Destroy the texture object id while its slice-1 DSV remains alive.
            Cmd::Destroy { id: DS_ARRAY },
            Cmd::BeginPass {
                colors: List::Slice(&clear_rt),
                depth: DepthAttachment {
                    dsv: DS_ARRAY_DSV1,
                    depth_load: 0,
                    stencil_load: 0,
                    clear_depth: 1.0,
                    clear_stencil: 0,
                },
            },
            Cmd::SetDynamic {
                state: DynamicState {
                    blend_factor: [1.0; 4],
                    stencil_ref: 0x22,
                },
            },
            Cmd::SetState {
                state: depth_state(DSS_STENCIL_EQ_KEEP),
            },
            Cmd::SetViewports {
                viewports: List::Slice(&VIEWPORT),
            },
            Cmd::SetConstantBytes {
                stage: ShaderStage::Pixel,
                slot: 0,
                bytes: &zero_cb,
            },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vb_front),
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::EndPass,
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let color = present_rt(&mut rig);
        let stats = rig.exec.lazy_depth_stats();
        (color, stats)
    };

    let (off_color, _) = run(false);
    let (on_color, stats) = run(true);
    assert_eq!(stats.upgraded[UpgradeReason::StencilDraw as usize], 1);
    assert_eq!(on_color, off_color);
}

#[test]
fn merged_pass_first_draw_clear_elide_and_upload_upgrade_match_off() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |lazy: bool| {
        let mut rig = make_rig(lazy);
        rig.exec.set_clear_elide(true);
        let zero_cb = floats(&[0.0, 0.0, 0.0, 0.0]);
        let clear_rt = [ColorAttachment {
            rtv: RTV,
            load: LoadAction::Clear,
            clear: [0.0, 0.0, 0.0, 1.0],
        }];
        let load_rt = [ColorAttachment {
            rtv: RTV,
            load: LoadAction::Load,
            clear: [0.0; 4],
        }];
        let vb_front = [VertexBuffer {
            buffer: DEPTH_VB_FRONT,
            stride: 28,
            offset: 0,
        }];
        let vb_mid = [VertexBuffer {
            buffer: DEPTH_VB_MID,
            stride: 28,
            offset: 0,
        }];
        let left_vp = [Viewport {
            x: 0.0,
            y: 0.0,
            width: (SIZE / 2) as f32,
            height: SIZE as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];

        // (a) Merged lingering pass: Pass 1 draws left half depth-only and lingers; Pass 2 merges
        //     with `stencil_load = Clear(0x55)` and then runs a stencil draw (`EQUAL 0x55`).
        rig.exec_cmds(&[
            Cmd::CreateTexture2D {
                id: DS_TEX,
                desc: ds_tex_desc(DXGI_R24G8_TYPELESS, 1, 1),
                row_pitch: 0,
                init: Data::None,
            },
            Cmd::CreateView {
                id: DS_DSV,
                kind: ViewKind::DepthStencil,
                desc: dsv_desc(DS_TEX, DXGI_D24_UNORM_S8_UINT),
            },
            Cmd::BeginPass {
                colors: List::Slice(&clear_rt),
                depth: DepthAttachment {
                    dsv: DS_DSV,
                    depth_load: 1,
                    stencil_load: 1,
                    clear_depth: 0.8,
                    clear_stencil: 0x11,
                },
            },
            Cmd::SetState {
                state: depth_state(DSS_DEPTH_WRITE),
            },
            Cmd::SetViewports {
                viewports: List::Slice(&left_vp),
            },
            Cmd::SetConstantBytes {
                stage: ShaderStage::Pixel,
                slot: 0,
                bytes: &zero_cb,
            },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vb_front),
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::EndPass,
            // Pass 2: same attachments, `depth_load = Load`, `stencil_load = Clear(0x55)`.
            Cmd::BeginPass {
                colors: List::Slice(&load_rt),
                depth: DepthAttachment {
                    dsv: DS_DSV,
                    depth_load: 0,   // Load
                    stencil_load: 1, // Clear(0x55) -> folded into lazy_depth + merged
                    clear_depth: 1.0,
                    clear_stencil: 0x55,
                },
            },
            Cmd::SetDynamic {
                state: DynamicState {
                    blend_factor: [1.0; 4],
                    stencil_ref: 0x55,
                },
            },
            Cmd::SetState {
                state: depth_state(DSS_STENCIL_EQ_INCR),
            },
            Cmd::SetViewports {
                viewports: List::Slice(&VIEWPORT),
            },
            Cmd::SetConstantBytes {
                stage: ShaderStage::Pixel,
                slot: 0,
                bytes: &zero_cb,
            },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vb_mid),
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::EndPass,
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let merged_color = present_rt(&mut rig);
        let merged_d24 = readback_bytes(&mut rig, DS_TEX, 0, (SIZE * SIZE * 4) as usize);

        // (b) `clear_elide` on redundant depth clear still records the updated stencil `0x66`, and
        //     the first draw of a fresh pass (`stencil_load = Load`) upgrades and sees `0x66`.
        rig.exec_cmds(&[
            Cmd::CreateTexture2D {
                id: DS_TEX2,
                desc: ds_tex_desc(DXGI_D24_UNORM_S8_UINT, 1, 1),
                row_pitch: 0,
                init: Data::None,
            },
            Cmd::CreateView {
                id: DS_DSV2,
                kind: ViewKind::DepthStencil,
                desc: dsv_desc(DS_TEX2, DXGI_D24_UNORM_S8_UINT),
            },
            Cmd::ClearDepthStencilView {
                dsv: DS_DSV2,
                flags: 3,
                depth: 1.0,
                stencil: 0x11,
            },
            // Redundant depth=1.0 (eligible for clear_elide), new stencil=0x66.
            Cmd::ClearDepthStencilView {
                dsv: DS_DSV2,
                flags: 3,
                depth: 1.0,
                stencil: 0x66,
            },
            Cmd::BeginPass {
                colors: List::Slice(&clear_rt),
                depth: DepthAttachment {
                    dsv: DS_DSV2,
                    depth_load: 0,
                    stencil_load: 0,
                    clear_depth: 1.0,
                    clear_stencil: 0,
                },
            },
            Cmd::SetDynamic {
                state: DynamicState {
                    blend_factor: [1.0; 4],
                    stencil_ref: 0x66,
                },
            },
            Cmd::SetState {
                state: depth_state(DSS_STENCIL_EQ_INCR),
            },
            Cmd::SetViewports {
                viewports: List::Slice(&VIEWPORT),
            },
            Cmd::SetConstantBytes {
                stage: ShaderStage::Pixel,
                slot: 0,
                bytes: &zero_cb,
            },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vb_front),
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::EndPass,
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let elide_color = present_rt(&mut rig);
        let elide_d24 = readback_bytes(&mut rig, DS_TEX2, 0, (SIZE * SIZE * 4) as usize);

        // (c) First draw of a fresh pass (before encoder open) triggers upgrade after inline
        //     `BeginPass(depth_load = Clear(1.0), stencil_load = Clear(0x33))`.
        rig.exec_cmds(&[
            Cmd::CreateTexture2D {
                id: DS_ARRAY,
                desc: ds_tex_desc(DXGI_D24_UNORM_S8_UINT, 1, 1),
                row_pitch: 0,
                init: Data::None,
            },
            Cmd::CreateView {
                id: DS_ARRAY_DSV0,
                kind: ViewKind::DepthStencil,
                desc: dsv_desc(DS_ARRAY, DXGI_D24_UNORM_S8_UINT),
            },
            Cmd::BeginPass {
                colors: List::Slice(&clear_rt),
                depth: DepthAttachment {
                    dsv: DS_ARRAY_DSV0,
                    depth_load: 1,
                    stencil_load: 1,
                    clear_depth: 1.0,
                    clear_stencil: 0x33,
                },
            },
            Cmd::SetDynamic {
                state: DynamicState {
                    blend_factor: [1.0; 4],
                    stencil_ref: 0x33,
                },
            },
            Cmd::SetState {
                state: depth_state(DSS_STENCIL_EQ_INCR),
            },
            Cmd::SetViewports {
                viewports: List::Slice(&VIEWPORT),
            },
            Cmd::SetConstantBytes {
                stage: ShaderStage::Pixel,
                slot: 0,
                bytes: &zero_cb,
            },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vb_front),
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::EndPass,
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let first_draw_color = present_rt(&mut rig);
        let first_draw_d24 = readback_bytes(&mut rig, DS_ARRAY, 0, (SIZE * SIZE * 4) as usize);

        // (d) `Cmd::UpdateSubresource` on a lazy depth texture promotes (`UpgradeReason::Upload`).
        let upload_bytes = vec![0x7fu8; (SIZE * SIZE * 4) as usize];
        rig.exec_cmds(&[
            Cmd::CreateTexture2D {
                id: DS_32S8,
                desc: ds_tex_desc(DXGI_D24_UNORM_S8_UINT, 1, 1),
                row_pitch: 0,
                init: Data::None,
            },
            Cmd::UpdateSubresource {
                id: DS_32S8,
                subresource: 0,
                dst_box: None,
                row_pitch: SIZE * 4,
                depth_pitch: SIZE * SIZE * 4,
                data: Data::Inline(&upload_bytes),
            },
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let upload_d24 = readback_bytes(&mut rig, DS_32S8, 0, (SIZE * SIZE * 4) as usize);
        let stats = rig.exec.lazy_depth_stats();
        (
            merged_color,
            merged_d24,
            elide_color,
            elide_d24,
            first_draw_color,
            first_draw_d24,
            upload_d24,
            stats,
        )
    };

    let (off_mc, off_md, off_ec, off_ed, off_fc, off_fd, off_up, _) = run(false);
    let (on_mc, on_md, on_ec, on_ed, on_fc, on_fd, on_up, stats) = run(true);

    assert_eq!(stats.upgraded[UpgradeReason::StencilDraw as usize], 3);
    assert_eq!(stats.upgraded[UpgradeReason::Upload as usize], 1);
    assert_eq!(on_mc, off_mc);
    assert_eq!(on_md, off_md);
    assert_eq!(on_ec, off_ec);
    assert_eq!(on_ed, off_ed);
    assert_eq!(on_fc, off_fc);
    assert_eq!(on_fd, off_fd);
    assert_eq!(on_up, off_up);
    let center = ((SIZE / 2 * SIZE + SIZE / 2) * 4) as usize;
    assert_eq!(on_ed[center + 3], 0x67, "stencil 0x66 incremented to 0x67");
    assert_eq!(on_fd[center + 3], 0x34, "stencil 0x33 incremented to 0x34");
}

/// Verifies that a partial-area `BeginPass` stencil clear (depth texture larger than the colour
/// RT) promotes a lazy `Depth32Float` depth buffer and matches switch-off byte-for-byte. Metal's
/// `Clear` load clears the entire attachment (`draw.rs:601-609` sets `renderTargetWidth`/`Height`
/// only for attachment-less passes, matching D3D `ClearDepthStencilView`), so both arms clear the
/// full `2*SIZE x 2*SIZE` stencil plane to `0x22`.
#[test]
fn partial_area_begin_pass_stencil_clear_promotes_and_matches_off() {
    vmmate_gpulock::gpu_test_guard!();
    let big = SIZE * 2;
    let run = |lazy: bool| {
        let mut rig = make_rig(lazy);
        let big_bytes = (big * big * 4) as usize;
        if rig.heap.len() < big_bytes {
            rig.heap.resize(big_bytes, 0);
        }
        let zero_cb = floats(&[0.0, 0.0, 0.0, 0.0]);
        let clear_rt = [ColorAttachment {
            rtv: RTV,
            load: LoadAction::Clear,
            clear: [0.0, 0.0, 0.0, 1.0],
        }];
        let vb_front = [VertexBuffer {
            buffer: DEPTH_VB_FRONT,
            stride: 28,
            offset: 0,
        }];
        let big_desc = Texture2DDesc {
            width: big,
            height: big,
            ..ds_tex_desc(DXGI_D24_UNORM_S8_UINT, 1, 1)
        };
        rig.exec_cmds(&[
            Cmd::CreateTexture2D {
                id: DS_TEX,
                desc: big_desc,
                row_pitch: 0,
                init: Data::None,
            },
            Cmd::CreateView {
                id: DS_DSV,
                kind: ViewKind::DepthStencil,
                desc: dsv_desc(DS_TEX, DXGI_D24_UNORM_S8_UINT),
            },
            // Clear the entire 2*SIZE x 2*SIZE depth+stencil target to stencil 0x11.
            Cmd::ClearDepthStencilView {
                dsv: DS_DSV,
                flags: 3,
                depth: 1.0,
                stencil: 0x11,
            },
            // BeginPass with smaller SIZE x SIZE colour RT + 2*SIZE x 2*SIZE depth target and
            // stencil_load = Clear(0x22): lazy depth promotes and lets Metal execute Clear(0x22),
            // matching switch-off byte-for-byte.
            Cmd::BeginPass {
                colors: List::Slice(&clear_rt),
                depth: DepthAttachment {
                    dsv: DS_DSV,
                    depth_load: 1,   // Clear(0.9)
                    stencil_load: 1, // Clear(0x22)
                    clear_depth: 0.9,
                    clear_stencil: 0x22,
                },
            },
            Cmd::SetState {
                state: depth_state(DSS_DEPTH_WRITE),
            },
            Cmd::SetViewports {
                viewports: List::Slice(&VIEWPORT),
            },
            Cmd::SetConstantBytes {
                stage: ShaderStage::Pixel,
                slot: 0,
                bytes: &zero_cb,
            },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vb_front),
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::EndPass,
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let d24 = readback_bytes(&mut rig, DS_TEX, 0, big_bytes);
        let fmt = rig.exec.texture_metal_format(DS_TEX);
        let stats = rig.exec.lazy_depth_stats();
        (d24, fmt, stats)
    };

    let (off_d24, _, _) = run(false);
    let (on_d24, fmt, stats) = run(true);

    assert_eq!(fmt, Some(PixelFormat::Depth32FloatStencil8));
    assert_eq!(stats.upgraded[UpgradeReason::StencilDraw as usize], 1);
    assert_eq!(on_d24, off_d24);
    let stencil_at = |buf: &[u8], x: u32, y: u32| buf[((y * big + x) * 4 + 3) as usize];
    assert_eq!(
        stencil_at(&on_d24, SIZE / 2, SIZE / 2),
        0x22,
        "inner pass area cleared to 0x22"
    );
    assert_eq!(
        stencil_at(&on_d24, SIZE + SIZE / 2, SIZE + SIZE / 2),
        stencil_at(&off_d24, SIZE + SIZE / 2, SIZE + SIZE / 2),
        "outer area matches off arm"
    );
    assert_eq!(
        stencil_at(&on_d24, SIZE + SIZE / 2, SIZE + SIZE / 2),
        0x22,
        "outer area cleared to 0x22 by Metal's whole-attachment Clear load"
    );
}

#[test]
fn mid_pass_unrelated_lazy_upgrade_during_merged_pass_preserves_prior_draws() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |lazy: bool| {
        let mut rig = make_rig(lazy);
        let zero_cb = floats(&[0.0, 0.0, 0.0, 0.0]);
        let clear_rt = [ColorAttachment {
            rtv: RTV,
            load: LoadAction::Clear,
            clear: [0.0, 0.0, 0.0, 1.0],
        }];
        // DontCare colour + DontCare depth merges into Pass 1's lingering encoder with
        // `pass.opened = true` while leaving `Load::DontCare` on `self.pass`.
        let dontcare_rt = [ColorAttachment {
            rtv: RTV,
            load: LoadAction::DontCare,
            clear: [0.0; 4],
        }];
        let vb_front = [VertexBuffer {
            buffer: DEPTH_VB_FRONT,
            stride: 28,
            offset: 0,
        }];
        let vb_mid = [VertexBuffer {
            buffer: DEPTH_VB_MID,
            stride: 28,
            offset: 0,
        }];
        let left_vp = [Viewport {
            x: 0.0,
            y: 0.0,
            width: (SIZE / 2) as f32,
            height: SIZE as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];
        let right_vp = [Viewport {
            x: (SIZE / 2) as f32,
            y: 0.0,
            width: (SIZE / 2) as f32,
            height: SIZE as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];

        rig.exec_cmds(&[
            Cmd::CreateTexture2D {
                id: DS_TEX,
                desc: ds_tex_desc(DXGI_R24G8_TYPELESS, 1, 1),
                row_pitch: 0,
                init: Data::None,
            },
            Cmd::CreateView {
                id: DS_DSV,
                kind: ViewKind::DepthStencil,
                desc: dsv_desc(DS_TEX, DXGI_D24_UNORM_S8_UINT),
            },
            // Unrelated lazy depth texture that will be upgraded mid-pass.
            Cmd::CreateTexture2D {
                id: DS_TEX2,
                desc: ds_tex_desc(DXGI_R24G8_TYPELESS, 1, 1),
                row_pitch: 0,
                init: Data::None,
            },
            // Pass 1: clear RT black + depth 1.0, draw red at z=0.25 on left half, linger.
            Cmd::BeginPass {
                colors: List::Slice(&clear_rt),
                depth: DepthAttachment {
                    dsv: DS_DSV,
                    depth_load: 1,
                    stencil_load: 1,
                    clear_depth: 1.0,
                    clear_stencil: 0x00,
                },
            },
            Cmd::SetState {
                state: depth_state(DSS_DEPTH_WRITE),
            },
            Cmd::SetViewports {
                viewports: List::Slice(&left_vp),
            },
            Cmd::SetConstantBytes {
                stage: ShaderStage::Pixel,
                slot: 0,
                bytes: &zero_cb,
            },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vb_front),
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::EndPass,
            // Pass 2: merges into Pass 1's lingering encoder with DontCare loads, then draws
            // red on the left half again before an unrelated lazy texture upgrades mid-pass.
            Cmd::BeginPass {
                colors: List::Slice(&dontcare_rt),
                depth: DepthAttachment {
                    dsv: DS_DSV,
                    depth_load: 2, // DontCare
                    stencil_load: 2,
                    clear_depth: 1.0,
                    clear_stencil: 0,
                },
            },
            Cmd::SetState {
                state: depth_state(DSS_DEPTH_WRITE),
            },
            Cmd::SetViewports {
                viewports: List::Slice(&left_vp),
            },
            Cmd::SetConstantBytes {
                stage: ShaderStage::Pixel,
                slot: 0,
                bytes: &zero_cb,
            },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vb_front),
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
        ]);
        // Mid-pass upgrade of UNRELATED lazy texture DS_TEX2 ends the active merged encoder
        // (under switch-off `ShareTexture` does not break the encoder, giving exact ground
        // truth for comparing against switch-on's mid-pass reopen).
        rig.exec_cmds(&[
            Any::Ext(Ext::ShareTexture {
                id: DS_TEX2,
                key: 0x5075_0001 + u64::from(lazy),
            }),
            // Second draw in Pass 2 reopens the pass on the right half: left half must keep its
            // prior red colour and z=0.25 depth (not discarded by stale Load::DontCare).
            Any::Core(Cmd::SetViewports {
                viewports: List::Slice(&right_vp),
            }),
            Any::Core(Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vb_mid),
            }),
            Any::Core(Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            }),
            Any::Core(Cmd::EndPass),
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let color = present_rt(&mut rig);
        let d24 = readback_bytes(&mut rig, DS_TEX, 0, (SIZE * SIZE * 4) as usize);
        let fmts = (
            rig.exec.texture_metal_format(DS_TEX),
            rig.exec.texture_metal_format(DS_TEX2),
        );
        let stats = rig.exec.lazy_depth_stats();
        (color, d24, fmts, stats)
    };

    let (off_color, off_d24, _, _) = run(false);
    let (on_color, on_d24, fmts, stats) = run(true);

    assert_eq!(
        fmts,
        (
            Some(PixelFormat::Depth32Float),
            Some(PixelFormat::Depth32FloatStencil8),
        )
    );
    assert_eq!(stats.upgraded[UpgradeReason::Share as usize], 1);
    assert_eq!(on_color, off_color);
    assert_eq!(on_d24, off_d24);
    let px = |buf: &[u8], x: u32, y: u32| {
        let i = ((y * SIZE + x) * 4) as usize;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    };
    assert_eq!(
        px(&on_color, SIZE / 4, SIZE / 2),
        [0, 0, 255, 255],
        "left half preserved prior red draw after unrelated mid-pass upgrade"
    );
    assert_eq!(
        px(&on_color, 3 * SIZE / 4, SIZE / 2),
        [255, 0, 0, 255],
        "right half drew blue after reopen"
    );
}
