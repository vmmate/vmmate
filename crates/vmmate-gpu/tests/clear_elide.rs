//! Exact redundant-clear elision (`VMMATE_GPU_CLEAR_ELIDE=1`, default off).
//!
//! Replays the FFXIV shadow-map pattern (repeated `ClearDepthStencilView` of an unwritten
//! `Depth16Unorm` shadow map interleaved with `SetShaderResources` inside a lingering render
//! pass) and verifies:
//! - fewer Metal render encoders and byte-identical pixels with `set_clear_elide(true)` vs off;
//! - negative invalidation tests (draw into target, `CopyResource` into target, compute UAV
//!   write into target, and A->B->A value changes) never falsely elide and match pixels.
#![cfg(target_os = "macos")]
mod common;
#[path = "../../vmmate-dxbc/tests/shaders/mod.rs"]
mod shaders;

use common::*;
use shaders::probe::{RET_FLOAT, dcl_thread_group, dcl_uav_typed, dim};
use vmmate_dxbc::ShaderKind::Compute;
use vmmate_dxbc::asm::*;
use vmmate_dxbc::opcodes::reg;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Any, Cmd, Data, Ext, List};

const DXGI_R16_TYPELESS: u32 = 53;
const DXGI_D16_UNORM: u32 = 55;
const DXGI_R16_UNORM: u32 = 56;
const DXGI_D32_FLOAT_S8X24_UINT: u32 = 20;

const BIND_SRV: u32 = 0x08;
const BIND_RTV: u32 = 0x20;
const BIND_DSV: u32 = 0x40;
const BIND_UAV: u32 = 0x80;

const UV_VB: u32 = 60;
const PS_SAMPLE: u32 = 61;
const SHADOW_TEX: u32 = 62;
const SHADOW_DSV: u32 = 63;
const SHADOW_SRV: u32 = 64;
const MAIN_DS_TEX: u32 = 65;
const MAIN_DSV: u32 = 66;
const COLOR_A: u32 = 67;
const RTV_A: u32 = 68;
const SRV_A: u32 = 69;
const UAV_A: u32 = 70;
const COLOR_GREEN: u32 = 71;
const CS_WRITE_GREEN: u32 = 72;

const DRAW: Cmd<'static> = Cmd::Draw {
    vertex_count: 3,
    instance_count: 1,
    start_vertex: 0,
    start_instance: 0,
};

const PRESENT: Cmd<'static> = Cmd::Present {
    texture: RT,
    hwnd: HWND,
    sync_interval: 0,
    flags: 0,
};

static VBS_UV: [VertexBuffer; 1] = [VertexBuffer {
    buffer: UV_VB,
    stride: 24,
    offset: 0,
}];

static FULL_4X4: [Viewport; 1] = [Viewport {
    x: 0.0,
    y: 0.0,
    width: 4.0,
    height: 4.0,
    min_depth: 0.0,
    max_depth: 1.0,
}];

static CLEAR_RT: [ColorAttachment; 1] = [ColorAttachment {
    rtv: RTV,
    load: LoadAction::Clear,
    clear: [0.0, 0.0, 0.0, 1.0],
}];

static LOAD_RT: [ColorAttachment; 1] = [ColorAttachment {
    rtv: RTV,
    load: LoadAction::Load,
    clear: [0.0; 4],
}];

static LOAD_A: [ColorAttachment; 1] = [ColorAttachment {
    rtv: RTV_A,
    load: LoadAction::Load,
    clear: [0.0; 4],
}];

/// Center BGRA8 pixel of the `SIZE x SIZE` (16x16) default scene render target,
/// after verifying frame dimensions, buffer length, and the untouched black corner.
fn center_bgra(frame: &Presented) -> [u8; 4] {
    assert_eq!((frame.hwnd, frame.width, frame.height), (HWND, SIZE, SIZE));
    assert_eq!(frame.pixels.len(), (SIZE * SIZE * 4) as usize);
    assert_eq!(
        frame.px(0, 0),
        [0, 0, 0, 255],
        "untouched corner (0,0) must hold the black clear background"
    );
    frame.px(SIZE / 2, SIZE / 2)
}

fn make_rig(elide: bool) -> Rig {
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    rig.exec.set_pass_churn(true, true, true);
    rig.exec.set_passopt(true);
    rig.exec.set_clear_elide(elide);

    #[rustfmt::skip]
    let verts = floats(&[
        -1.0, -1.0, 0.5, 0.5, 0.0, 1.0,
         0.0,  1.0, 0.5, 0.5, 0.0, 1.0,
         1.0, -1.0, 0.5, 0.5, 0.0, 1.0,
    ]);
    let ps = sampling_pixel_shader();
    let green_px: Vec<u8> = [0u8, 255, 0, 255].repeat(16);

    let shadow_desc = Texture2DDesc {
        mip_levels: 1,
        bind_flags: BIND_DSV | BIND_SRV,
        ..tex_desc(DXGI_R16_TYPELESS, 16, 16)
    };
    let main_ds_desc = Texture2DDesc {
        mip_levels: 1,
        bind_flags: BIND_DSV,
        ..tex_desc(DXGI_D32_FLOAT_S8X24_UINT, SIZE, SIZE)
    };
    let color_a_desc = Texture2DDesc {
        mip_levels: 1,
        bind_flags: BIND_RTV | BIND_SRV | BIND_UAV,
        ..tex_desc(DXGI_R8G8B8A8_UNORM, 4, 4)
    };
    let color_green_desc = Texture2DDesc {
        mip_levels: 1,
        bind_flags: BIND_SRV,
        ..tex_desc(DXGI_R8G8B8A8_UNORM, 4, 4)
    };

    // Compute shader writing green (0, 1, 0, 1) to every texel of 4x4 RWTexture2D u0.
    let mut a = Asm::new(Compute, 5, 0);
    dcl_thread_group(&mut a, 4, 4, 1);
    dcl_uav_typed(&mut a, 0, dim::TEX2D, RET_FLOAT);
    a.ins(
        "store_uav_typed",
        &[
            Opnd::dst(reg::UNORDERED_ACCESS_VIEW, &[0], "xyzw"),
            Opnd::src(reg::INPUT_THREAD_ID, &[], "xyyy"),
            Opnd::imm([
                0.0f32.to_bits(),
                1.0f32.to_bits(),
                0.0f32.to_bits(),
                1.0f32.to_bits(),
            ]),
        ],
    );
    a.ins("ret", &[]);
    let cs_dxbc = shader(&[], &[], &a);

    rig.exec_cmds::<Any<'_>>(&[
        Cmd::CreateBuffer {
            id: UV_VB,
            desc: BufferDesc {
                size: verts.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&verts),
        }
        .into(),
        Cmd::CreateShader {
            id: PS_SAMPLE,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps),
        }
        .into(),
        Cmd::CreateShader {
            id: CS_WRITE_GREEN,
            stage: ShaderStage::Compute,
            dxbc: Data::Inline(&cs_dxbc),
        }
        .into(),
        Cmd::CreateTexture2D {
            id: SHADOW_TEX,
            desc: shadow_desc,
            row_pitch: 0,
            init: Data::None,
        }
        .into(),
        Cmd::CreateView {
            id: SHADOW_DSV,
            kind: ViewKind::DepthStencil,
            desc: ViewDesc {
                resource: SHADOW_TEX,
                format: DXGI_D16_UNORM,
                dimension: 3,
                mip: 0,
                mip_levels: 1,
                ..Default::default()
            },
        }
        .into(),
        Cmd::CreateView {
            id: SHADOW_SRV,
            kind: ViewKind::ShaderResource,
            desc: ViewDesc {
                resource: SHADOW_TEX,
                format: DXGI_R16_UNORM,
                dimension: 4,
                mip: 0,
                mip_levels: 1,
                ..Default::default()
            },
        }
        .into(),
        Cmd::CreateTexture2D {
            id: MAIN_DS_TEX,
            desc: main_ds_desc,
            row_pitch: 0,
            init: Data::None,
        }
        .into(),
        Cmd::CreateView {
            id: MAIN_DSV,
            kind: ViewKind::DepthStencil,
            desc: ViewDesc {
                resource: MAIN_DS_TEX,
                format: DXGI_D32_FLOAT_S8X24_UINT,
                dimension: 3,
                mip: 0,
                mip_levels: 1,
                ..Default::default()
            },
        }
        .into(),
        Cmd::CreateTexture2D {
            id: COLOR_A,
            desc: color_a_desc,
            row_pitch: 0,
            init: Data::None,
        }
        .into(),
        Cmd::CreateView {
            id: RTV_A,
            kind: ViewKind::RenderTarget,
            desc: rtv_desc(COLOR_A),
        }
        .into(),
        Cmd::CreateView {
            id: SRV_A,
            kind: ViewKind::ShaderResource,
            desc: ViewDesc {
                resource: COLOR_A,
                dimension: 4,
                mip: 0,
                mip_levels: 1,
                ..Default::default()
            },
        }
        .into(),
        Ext::CreateUnorderedAccessView {
            id: UAV_A,
            desc: UavDesc {
                resource: COLOR_A,
                format: DXGI_R8G8B8A8_UNORM,
                dimension: 4,
                mip: 0,
                first: 0,
                count: 1,
                flags: 0,
            },
        }
        .into(),
        Cmd::CreateTexture2D {
            id: COLOR_GREEN,
            desc: color_green_desc,
            row_pitch: 16,
            init: Data::Inline(&green_px),
        }
        .into(),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

fn sample_into_rt<'a>(srv_slice: &'a [u32], ones: &'a [u8]) -> Vec<Any<'a>> {
    vec![
        Cmd::SetState {
            state: PipelineState {
                ps: PS_SAMPLE,
                ..state()
            },
        }
        .into(),
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&VBS_UV),
        }
        .into(),
        Cmd::SetConstantBytes {
            stage: ShaderStage::Vertex,
            slot: 0,
            bytes: ones,
        }
        .into(),
        Cmd::SetShaderResources {
            stage: ShaderStage::Pixel,
            start_slot: 0,
            views: List::Slice(srv_slice),
        }
        .into(),
        Cmd::SetViewports {
            viewports: List::Slice(&VIEWPORT),
        }
        .into(),
        DRAW.into(),
    ]
}

fn run_ffxiv_shadow_pattern(elide: bool) -> (vmmate_gpu::Stats, Presented) {
    let mut rig = make_rig(elide);
    let ones = floats(&[1.0, 1.0, 1.0, 1.0]);
    static SRV_SHADOW: [u32; 1] = [SHADOW_SRV];
    let main_ds_clear = DepthAttachment {
        dsv: MAIN_DSV,
        depth_load: LoadAction::Clear as u32,
        clear_depth: 1.0,
        stencil_load: LoadAction::Clear as u32,
        clear_stencil: 0,
    };
    let main_ds_load = DepthAttachment {
        dsv: MAIN_DSV,
        depth_load: LoadAction::Load as u32,
        clear_depth: 1.0,
        stencil_load: LoadAction::Load as u32,
        clear_stencil: 0,
    };

    let mut cmds: Vec<Any<'_>> = vec![
        // Initial clear of shadow map, then lingering main pass opens and samples it.
        Cmd::ClearDepthStencilView {
            dsv: SHADOW_DSV,
            flags: 1,
            depth: 0.75,
            stencil: 0,
        }
        .into(),
        Cmd::BeginPass {
            colors: List::Slice(&CLEAR_RT),
            depth: main_ds_clear,
        }
        .into(),
    ];
    cmds.extend(sample_into_rt(&SRV_SHADOW, &ones));
    cmds.push(Cmd::EndPass.into());

    // Repeat 4 times: ClearDSV(shadow, 0.75) -> BeginPass(RT+DS, Load) -> SetShaderResources(shadow) -> Draw -> EndPass.
    for _ in 0..4 {
        cmds.push(
            Cmd::ClearDepthStencilView {
                dsv: SHADOW_DSV,
                flags: 1,
                depth: 0.75,
                stencil: 0,
            }
            .into(),
        );
        cmds.push(
            Cmd::BeginPass {
                colors: List::Slice(&LOAD_RT),
                depth: main_ds_load,
            }
            .into(),
        );
        cmds.extend(sample_into_rt(&SRV_SHADOW, &ones));
        cmds.push(Cmd::EndPass.into());
    }
    cmds.push(PRESENT.into());

    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    let frame = rig.frames.pop().expect("presented frame");
    (rig.stats(), frame)
}

#[test]
fn ffxiv_shadow_map_redundant_clears_elide_with_identical_pixels() {
    vmmate_gpulock::gpu_test_guard!();
    let (off_stats, off_frame) = run_ffxiv_shadow_pattern(false);
    let (on_stats, on_frame) = run_ffxiv_shadow_pattern(true);
    assert_eq!(off_stats.elided_clears, 0);
    assert!(
        on_stats.elided_clears >= 4,
        "expected 4 redundant shadow clears elided, got {}",
        on_stats.elided_clears
    );
    assert!(
        on_stats.render_encoders < off_stats.render_encoders,
        "expected fewer render encoders with elision: on={} off={}",
        on_stats.render_encoders,
        off_stats.render_encoders
    );
    assert_eq!(
        on_frame.pixels, off_frame.pixels,
        "presented pixels must match bit-for-bit"
    );
    // Depth16Unorm cleared to 0.75 samples via R16Unorm SRV as (0.75, 0.0, 0.0, 1.0) -> R ~191 in BGRA8.
    let c = center_bgra(&on_frame);
    assert!(
        c[2] > 170 && c[2] < 210,
        "expected sampled depth ~191, got BGRA {c:?}"
    );
}

#[test]
fn negative_draw_invalidates_clean_clear() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |elide: bool| {
        let mut rig = make_rig(elide);
        let ones = floats(&[1.0, 1.0, 1.0, 1.0]);
        let green_cb = floats(&[0.0, 1.0, 0.0, 1.0]);
        static SRV_COLOR: [u32; 1] = [SRV_A];
        let mut cmds: Vec<Any<'_>> = vec![
            // Clear COLOR_A to red and flush it by sampling.
            Cmd::ClearRenderTargetView {
                rtv: RTV_A,
                color: [1.0, 0.0, 0.0, 1.0],
            }
            .into(),
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_RT),
                depth: DepthAttachment::default(),
            }
            .into(),
        ];
        cmds.extend(sample_into_rt(&SRV_COLOR, &ones));
        cmds.extend([
            Any::from(Cmd::EndPass),
            // Prove COLOR_A IS eligible before the pass attaches it (this duplicate elides).
            Cmd::ClearRenderTargetView {
                rtv: RTV_A,
                color: [1.0, 0.0, 0.0, 1.0],
            }
            .into(),
            // Render pass loads COLOR_A and draws green into it -> MUST invalidate!
            Cmd::BeginPass {
                colors: List::Slice(&LOAD_A),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::SetState { state: state() }.into(),
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&VBS_UV),
            }
            .into(),
            Cmd::SetConstantBytes {
                stage: ShaderStage::Vertex,
                slot: 0,
                bytes: &ones,
            }
            .into(),
            Cmd::SetConstantBytes {
                stage: ShaderStage::Pixel,
                slot: 0,
                bytes: &green_cb,
            }
            .into(),
            Cmd::SetViewports {
                viewports: List::Slice(&FULL_4X4),
            }
            .into(),
            DRAW.into(),
            Cmd::EndPass.into(),
            // Clear COLOR_A back to red -> must NOT be elided!
            Cmd::ClearRenderTargetView {
                rtv: RTV_A,
                color: [1.0, 0.0, 0.0, 1.0],
            }
            .into(),
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_RT),
                depth: DepthAttachment::default(),
            }
            .into(),
        ]);
        cmds.extend(sample_into_rt(&SRV_COLOR, &ones));
        cmds.extend([Any::from(Cmd::EndPass), PRESENT.into()]);
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![]);
        (rig.stats(), rig.frames.pop().expect("frame"))
    };
    let (_, off_frame) = run(false);
    let (on_stats, on_frame) = run(true);
    assert_eq!(
        on_stats.elided_clears, 1,
        "only the pre-pass duplicate should elide, not the post-pass clear"
    );
    assert_eq!(on_frame.pixels, off_frame.pixels);
    let c = center_bgra(&on_frame);
    assert!(
        c[2] > 240 && c[1] < 15,
        "expected red after re-clear, got BGRA {c:?}"
    );
}

#[test]
fn negative_copy_invalidates_clean_clear() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |elide: bool| {
        let mut rig = make_rig(elide);
        let ones = floats(&[1.0, 1.0, 1.0, 1.0]);
        static SRV_COLOR: [u32; 1] = [SRV_A];
        let mut cmds: Vec<Any<'_>> = vec![
            Cmd::ClearRenderTargetView {
                rtv: RTV_A,
                color: [1.0, 0.0, 0.0, 1.0],
            }
            .into(),
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_RT),
                depth: DepthAttachment::default(),
            }
            .into(),
        ];
        cmds.extend(sample_into_rt(&SRV_COLOR, &ones));
        cmds.extend([
            Any::from(Cmd::EndPass),
            // Prove COLOR_A IS eligible before CopyResource (this duplicate elides).
            Cmd::ClearRenderTargetView {
                rtv: RTV_A,
                color: [1.0, 0.0, 0.0, 1.0],
            }
            .into(),
            // CopyResource overwrites COLOR_A with green -> MUST invalidate!
            Ext::CopyResource {
                dst: COLOR_A,
                src: COLOR_GREEN,
            }
            .into(),
            // Clear COLOR_A back to red -> must NOT be elided!
            Cmd::ClearRenderTargetView {
                rtv: RTV_A,
                color: [1.0, 0.0, 0.0, 1.0],
            }
            .into(),
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_RT),
                depth: DepthAttachment::default(),
            }
            .into(),
        ]);
        cmds.extend(sample_into_rt(&SRV_COLOR, &ones));
        cmds.extend([Any::from(Cmd::EndPass), PRESENT.into()]);
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![]);
        (rig.stats(), rig.frames.pop().expect("frame"))
    };
    let (_, off_frame) = run(false);
    let (on_stats, on_frame) = run(true);
    assert_eq!(
        on_stats.elided_clears, 1,
        "only the pre-copy duplicate should elide, not the post-copy clear"
    );
    assert_eq!(on_frame.pixels, off_frame.pixels);
    let c = center_bgra(&on_frame);
    assert!(
        c[2] > 240 && c[1] < 15,
        "expected red after re-clear, got BGRA {c:?}"
    );
}

/// Regression test for pre-flush invalidation ordering: an unflushed held clear flushed by
/// `CopyResource` into the same texture MUST NOT leave the texture marked clean after the copy.
#[test]
fn negative_unflushed_copy_invalidates_clean_clear() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |elide: bool| {
        let mut rig = make_rig(elide);
        let ones = floats(&[1.0, 1.0, 1.0, 1.0]);
        static SRV_COLOR: [u32; 1] = [SRV_A];
        let mut cmds: Vec<Any<'_>> = vec![
            // Held clear (NOT yet flushed), immediately overwritten by CopyResource!
            Cmd::ClearRenderTargetView {
                rtv: RTV_A,
                color: [1.0, 0.0, 0.0, 1.0],
            }
            .into(),
            Ext::CopyResource {
                dst: COLOR_A,
                src: COLOR_GREEN,
            }
            .into(),
            // Clear COLOR_A back to red -> MUST NOT be elided!
            Cmd::ClearRenderTargetView {
                rtv: RTV_A,
                color: [1.0, 0.0, 0.0, 1.0],
            }
            .into(),
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_RT),
                depth: DepthAttachment::default(),
            }
            .into(),
        ];
        cmds.extend(sample_into_rt(&SRV_COLOR, &ones));
        cmds.extend([Any::from(Cmd::EndPass), PRESENT.into()]);
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![]);
        (rig.stats(), rig.frames.pop().expect("frame"))
    };
    let (_, off_frame) = run(false);
    let (on_stats, on_frame) = run(true);
    assert_eq!(
        on_stats.elided_clears, 0,
        "clear after unflushed-clear + CopyResource must not be elided"
    );
    assert_eq!(on_frame.pixels, off_frame.pixels);
    let c = center_bgra(&on_frame);
    assert!(
        c[2] > 240 && c[1] < 15,
        "expected red after re-clear, got BGRA {c:?}"
    );
}

#[test]
fn negative_uav_write_invalidates_clean_clear() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |elide: bool| {
        let mut rig = make_rig(elide);
        let ones = floats(&[1.0, 1.0, 1.0, 1.0]);
        static SRV_COLOR: [u32; 1] = [SRV_A];
        static CS_UAV: [u32; 1] = [UAV_A];
        let mut cmds: Vec<Any<'_>> = vec![
            // Bind compute shader + UAV BEFORE clear+flush so Dispatch itself (not BindUavs)
            // is what must invalidate COLOR_A!
            Ext::SetComputeShader {
                shader: CS_WRITE_GREEN,
            }
            .into(),
            Ext::SetUnorderedAccessViews {
                stage: ShaderStage::Compute,
                start_slot: 0,
                views: List::Slice(&CS_UAV),
                counts: List::Slice(&[]),
            }
            .into(),
            // First clear COLOR_A to red, flush via SRV.
            Cmd::ClearRenderTargetView {
                rtv: RTV_A,
                color: [1.0, 0.0, 0.0, 1.0],
            }
            .into(),
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_RT),
                depth: DepthAttachment::default(),
            }
            .into(),
        ];
        cmds.extend(sample_into_rt(&SRV_COLOR, &ones));
        cmds.extend([
            Any::from(Cmd::EndPass),
            // Prove COLOR_A IS eligible before Dispatch (this redundant clear elides when on).
            Cmd::ClearRenderTargetView {
                rtv: RTV_A,
                color: [1.0, 0.0, 0.0, 1.0],
            }
            .into(),
            // Compute Dispatch writes green through already-bound UAV_A -> MUST invalidate!
            Ext::Dispatch { x: 1, y: 1, z: 1 }.into(),
            // Clear COLOR_A back to red -> must NOT be elided!
            Cmd::ClearRenderTargetView {
                rtv: RTV_A,
                color: [1.0, 0.0, 0.0, 1.0],
            }
            .into(),
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_RT),
                depth: DepthAttachment::default(),
            }
            .into(),
        ]);
        cmds.extend(sample_into_rt(&SRV_COLOR, &ones));
        cmds.extend([Any::from(Cmd::EndPass), PRESENT.into()]);
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![]);
        (rig.stats(), rig.frames.pop().expect("frame"))
    };
    let (_, off_frame) = run(false);
    let (on_stats, on_frame) = run(true);
    // Exactly 1 clear elided (the pre-Dispatch duplicate), 0 elided after Dispatch!
    assert_eq!(
        on_stats.elided_clears, 1,
        "only the pre-Dispatch duplicate should elide, not the post-Dispatch clear"
    );
    assert_eq!(on_frame.pixels, off_frame.pixels);
    let c = center_bgra(&on_frame);
    assert!(
        c[2] > 240 && c[1] < 15,
        "expected red after re-clear, got BGRA {c:?}"
    );
}

#[test]
fn negative_value_change_aba_does_not_elide() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |elide: bool| {
        let mut rig = make_rig(elide);
        let ones = floats(&[1.0, 1.0, 1.0, 1.0]);
        static SRV_SHADOW: [u32; 1] = [SHADOW_SRV];
        let mut cmds: Vec<Any<'_>> = vec![
            Cmd::ClearDepthStencilView {
                dsv: SHADOW_DSV,
                flags: 1,
                depth: 0.75,
                stencil: 0,
            }
            .into(),
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_RT),
                depth: DepthAttachment::default(),
            }
            .into(),
        ];
        cmds.extend(sample_into_rt(&SRV_SHADOW, &ones));
        cmds.extend([
            Any::from(Cmd::EndPass),
            // Queue 0.25 then 0.75 before flush: neither may be elided!
            Cmd::ClearDepthStencilView {
                dsv: SHADOW_DSV,
                flags: 1,
                depth: 0.25,
                stencil: 0,
            }
            .into(),
            Cmd::ClearDepthStencilView {
                dsv: SHADOW_DSV,
                flags: 1,
                depth: 0.75,
                stencil: 0,
            }
            .into(),
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_RT),
                depth: DepthAttachment::default(),
            }
            .into(),
        ]);
        cmds.extend(sample_into_rt(&SRV_SHADOW, &ones));
        cmds.extend([Any::from(Cmd::EndPass), PRESENT.into()]);
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![]);
        (rig.stats(), rig.frames.pop().expect("frame"))
    };
    let (_, off_frame) = run(false);
    let (on_stats, on_frame) = run(true);
    assert_eq!(on_stats.elided_clears, 0);
    assert_eq!(on_frame.pixels, off_frame.pixels);
    let c = center_bgra(&on_frame);
    assert!(
        c[2] > 170 && c[2] < 210,
        "expected sampled depth ~191 (0.75) after A->B->A, got BGRA {c:?}"
    );
}

const DXGI_R8G8B8A8_TYPELESS: u32 = 27;
const DXGI_R8G8B8A8_UINT: u32 = 30;
const TEX_UPG: u32 = 80;
const RTV_UPG: u32 = 81;
const SRV_UPG: u32 = 82;
const SRV_UPG_UINT: u32 = 83;
const UAV_UPG: u32 = 84;

/// Finding 3 regression: `[Clear(A, red), Clear(A, NaN), Clear(A, red)]` before flush.
/// Clear #2 has `elide = None` and MUST invalidate `A` when executed so Clear #3 is not elided.
#[test]
fn negative_nan_clear_between_identical_clears_does_not_elide() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |elide: bool| {
        let mut rig = make_rig(elide);
        let ones = floats(&[1.0, 1.0, 1.0, 1.0]);
        static SRV_COLOR: [u32; 1] = [SRV_A];
        let mut cmds: Vec<Any<'_>> = vec![
            Cmd::ClearRenderTargetView {
                rtv: RTV_A,
                color: [1.0, 0.0, 0.0, 1.0],
            }
            .into(),
            Cmd::ClearRenderTargetView {
                rtv: RTV_A,
                color: [f32::NAN, 0.0, 0.0, 1.0],
            }
            .into(),
            Cmd::ClearRenderTargetView {
                rtv: RTV_A,
                color: [1.0, 0.0, 0.0, 1.0],
            }
            .into(),
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_RT),
                depth: DepthAttachment::default(),
            }
            .into(),
        ];
        cmds.extend(sample_into_rt(&SRV_COLOR, &ones));
        cmds.extend([Any::from(Cmd::EndPass), PRESENT.into()]);
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![]);
        (rig.stats(), rig.frames.pop().expect("frame"))
    };
    let (_, off_frame) = run(false);
    let (on_stats, on_frame) = run(true);
    assert_eq!(
        on_stats.elided_clears, 0,
        "Clear #3 after an intervening NaN clear must not be elided"
    );
    assert_eq!(on_frame.pixels, off_frame.pixels);
    let c = center_bgra(&on_frame);
    assert!(
        c[2] > 240 && c[1] < 15,
        "expected red after re-clear, got BGRA {c:?}"
    );
}

/// Finding 5 regression: `Ext::Discard` after an unflushed held clear followed by a flush
/// must not leave `A` marked clean or keep stale `held_discards` alive for a later `Load` pass.
#[test]
fn negative_discard_after_held_clear_does_not_elide_or_corrupt() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |elide: bool| {
        let mut rig = make_rig(elide);
        let ones = floats(&[1.0, 1.0, 1.0, 1.0]);
        static SRV_COLOR: [u32; 1] = [SRV_A];
        let mut cmds: Vec<Any<'_>> = vec![
            // Held clear (unflushed), then Ext::Discard(COLOR_A), then Fence flushes held_clears.
            Cmd::ClearRenderTargetView {
                rtv: RTV_A,
                color: [1.0, 0.0, 0.0, 1.0],
            }
            .into(),
            Ext::Discard { id: COLOR_A }.into(),
            Cmd::Fence { value: 1 }.into(),
            // Clear COLOR_A back to red -> MUST NOT elide and MUST clear any held discard.
            Cmd::ClearRenderTargetView {
                rtv: RTV_A,
                color: [1.0, 0.0, 0.0, 1.0],
            }
            .into(),
            // Load COLOR_A in a pass (no draws) -> must preserve red, not turn into DontCare!
            Cmd::BeginPass {
                colors: List::Slice(&LOAD_A),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::EndPass.into(),
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_RT),
                depth: DepthAttachment::default(),
            }
            .into(),
        ];
        cmds.extend(sample_into_rt(&SRV_COLOR, &ones));
        cmds.extend([Any::from(Cmd::EndPass), PRESENT.into()]);
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![]);
        (rig.stats(), rig.frames.pop().expect("frame"))
    };
    let (_, off_frame) = run(false);
    let (on_stats, on_frame) = run(true);
    assert_eq!(
        on_stats.elided_clears, 0,
        "clear after Discard must not be elided"
    );
    assert_eq!(on_frame.pixels, off_frame.pixels);
    let c = center_bgra(&on_frame);
    assert!(
        c[2] > 240 && c[1] < 15,
        "expected red after re-clear and Load pass, got BGRA {c:?}"
    );
}

/// Finding 1 regression: `upgrade_texture` -> `swap_texture` while `self.pass` is open must
/// repoint `pass.parents` so a subsequent `Draw` invalidates the new texture instead of the old.
#[test]
fn negative_upgrade_texture_while_pass_open_invalidates_draw() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |elide: bool| {
        let mut rig = make_rig(elide);
        let ones = floats(&[1.0, 1.0, 1.0, 1.0]);
        let green_cb = floats(&[0.0, 1.0, 0.0, 1.0]);
        static SRV_U: [u32; 1] = [SRV_UPG];
        static LOAD_U: [ColorAttachment; 1] = [ColorAttachment {
            rtv: RTV_UPG,
            load: LoadAction::Load,
            clear: [0.0; 4],
        }];
        let upg_desc = Texture2DDesc {
            mip_levels: 1,
            bind_flags: BIND_RTV | BIND_SRV,
            ..tex_desc(DXGI_R8G8B8A8_TYPELESS, 4, 4)
        };
        let mut cmds: Vec<Any<'_>> = vec![
            Cmd::CreateTexture2D {
                id: TEX_UPG,
                desc: upg_desc,
                row_pitch: 0,
                init: Data::None,
            }
            .into(),
            Cmd::CreateView {
                id: RTV_UPG,
                kind: ViewKind::RenderTarget,
                desc: ViewDesc {
                    resource: TEX_UPG,
                    format: DXGI_R8G8B8A8_UNORM,
                    dimension: 4,
                    mip: 0,
                    mip_levels: 1,
                    ..Default::default()
                },
            }
            .into(),
            Cmd::CreateView {
                id: SRV_UPG,
                kind: ViewKind::ShaderResource,
                desc: ViewDesc {
                    resource: TEX_UPG,
                    format: DXGI_R8G8B8A8_UNORM,
                    dimension: 4,
                    mip: 0,
                    mip_levels: 1,
                    ..Default::default()
                },
            }
            .into(),
            // Open pass on TEX_UPG, then trigger upgrade_texture -> swap_texture mid-pass!
            Cmd::BeginPass {
                colors: List::Slice(&LOAD_U),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::CreateView {
                id: SRV_UPG_UINT,
                kind: ViewKind::ShaderResource,
                desc: ViewDesc {
                    resource: TEX_UPG,
                    format: DXGI_R8G8B8A8_UINT,
                    dimension: 4,
                    mip: 0,
                    mip_levels: 1,
                    ..Default::default()
                },
            }
            .into(),
            // Clear the upgraded texture to red, then Draw green inside the still-open pass!
            Cmd::ClearRenderTargetView {
                rtv: RTV_UPG,
                color: [1.0, 0.0, 0.0, 1.0],
            }
            .into(),
            Cmd::SetState { state: state() }.into(),
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&VBS_UV),
            }
            .into(),
            Cmd::SetConstantBytes {
                stage: ShaderStage::Vertex,
                slot: 0,
                bytes: &ones,
            }
            .into(),
            Cmd::SetConstantBytes {
                stage: ShaderStage::Pixel,
                slot: 0,
                bytes: &green_cb,
            }
            .into(),
            Cmd::SetViewports {
                viewports: List::Slice(&FULL_4X4),
            }
            .into(),
            DRAW.into(),
            Cmd::EndPass.into(),
            // Clear back to red -> MUST NOT be elided!
            Cmd::ClearRenderTargetView {
                rtv: RTV_UPG,
                color: [1.0, 0.0, 0.0, 1.0],
            }
            .into(),
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_RT),
                depth: DepthAttachment::default(),
            }
            .into(),
        ];
        cmds.extend(sample_into_rt(&SRV_U, &ones));
        cmds.extend([Any::from(Cmd::EndPass), PRESENT.into()]);
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![]);
        (rig.stats(), rig.frames.pop().expect("frame"))
    };
    let (_, off_frame) = run(false);
    let (on_stats, on_frame) = run(true);
    assert_eq!(
        on_stats.elided_clears, 0,
        "clear after draw into upgraded pass target must not be elided"
    );
    assert_eq!(on_frame.pixels, off_frame.pixels);
    let c = center_bgra(&on_frame);
    assert!(
        c[2] > 240 && c[1] < 15,
        "expected red after re-clear, got BGRA {c:?}"
    );
}

/// Finding 2 regression: `upgrade_texture` -> `replace_uav_textures` with a bound subresource
/// UAV (`UavBind.parent == Some(parent)`) must repoint `UavBind.parent` so a later `Dispatch`
/// invalidates the new texture.
#[test]
fn negative_upgrade_texture_with_bound_subresource_uav_invalidates_dispatch() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |elide: bool| {
        let mut rig = make_rig(elide);
        let ones = floats(&[1.0, 1.0, 1.0, 1.0]);
        static SRV_U: [u32; 1] = [SRV_UPG];
        static CS_UAV_U: [u32; 1] = [UAV_UPG];
        // 2 mips so mip-0 UAV is a view (!Arc::ptr_eq(&v.texture, &v.parent)) -> UavBind.parent = Some.
        let upg_desc = Texture2DDesc {
            mip_levels: 2,
            bind_flags: BIND_RTV | BIND_SRV | BIND_UAV,
            ..tex_desc(DXGI_R8G8B8A8_TYPELESS, 4, 4)
        };
        let mut cmds: Vec<Any<'_>> = vec![
            Cmd::CreateTexture2D {
                id: TEX_UPG,
                desc: upg_desc,
                row_pitch: 0,
                init: Data::None,
            }
            .into(),
            Cmd::CreateView {
                id: RTV_UPG,
                kind: ViewKind::RenderTarget,
                desc: ViewDesc {
                    resource: TEX_UPG,
                    format: DXGI_R8G8B8A8_UNORM,
                    dimension: 4,
                    mip: 0,
                    mip_levels: 1,
                    ..Default::default()
                },
            }
            .into(),
            Cmd::CreateView {
                id: SRV_UPG,
                kind: ViewKind::ShaderResource,
                desc: ViewDesc {
                    resource: TEX_UPG,
                    format: DXGI_R8G8B8A8_UNORM,
                    dimension: 4,
                    mip: 0,
                    mip_levels: 1,
                    ..Default::default()
                },
            }
            .into(),
            Ext::CreateUnorderedAccessView {
                id: UAV_UPG,
                desc: UavDesc {
                    resource: TEX_UPG,
                    format: DXGI_R8G8B8A8_UNORM,
                    dimension: 4,
                    mip: 0,
                    first: 0,
                    count: 1,
                    flags: 0,
                },
            }
            .into(),
            // Bind subresource UAV BEFORE upgrade_texture!
            Ext::SetComputeShader {
                shader: CS_WRITE_GREEN,
            }
            .into(),
            Ext::SetUnorderedAccessViews {
                stage: ShaderStage::Compute,
                start_slot: 0,
                views: List::Slice(&CS_UAV_U),
                counts: List::Slice(&[]),
            }
            .into(),
            // Trigger upgrade_texture -> swap_texture -> replace_uav_textures!
            Cmd::CreateView {
                id: SRV_UPG_UINT,
                kind: ViewKind::ShaderResource,
                desc: ViewDesc {
                    resource: TEX_UPG,
                    format: DXGI_R8G8B8A8_UINT,
                    dimension: 4,
                    mip: 0,
                    mip_levels: 1,
                    ..Default::default()
                },
            }
            .into(),
            // Clear upgraded texture to red and flush via sampling.
            Cmd::ClearRenderTargetView {
                rtv: RTV_UPG,
                color: [1.0, 0.0, 0.0, 1.0],
            }
            .into(),
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_RT),
                depth: DepthAttachment::default(),
            }
            .into(),
        ];
        cmds.extend(sample_into_rt(&SRV_U, &ones));
        cmds.extend([
            Any::from(Cmd::EndPass),
            // Prove the upgraded texture IS eligible before Dispatch (this duplicate elides).
            Cmd::ClearRenderTargetView {
                rtv: RTV_UPG,
                color: [1.0, 0.0, 0.0, 1.0],
            }
            .into(),
            // Dispatch writes green through the bound upgraded subresource UAV -> MUST invalidate!
            Ext::Dispatch { x: 1, y: 1, z: 1 }.into(),
            // Clear back to red -> MUST NOT be elided!
            Cmd::ClearRenderTargetView {
                rtv: RTV_UPG,
                color: [1.0, 0.0, 0.0, 1.0],
            }
            .into(),
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_RT),
                depth: DepthAttachment::default(),
            }
            .into(),
        ]);
        cmds.extend(sample_into_rt(&SRV_U, &ones));
        cmds.extend([Any::from(Cmd::EndPass), PRESENT.into()]);
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![]);
        (rig.stats(), rig.frames.pop().expect("frame"))
    };
    let (_, off_frame) = run(false);
    let (on_stats, on_frame) = run(true);
    assert_eq!(
        on_stats.elided_clears, 1,
        "only the pre-Dispatch duplicate on the upgraded texture should elide, not the post-Dispatch clear"
    );
    assert_eq!(on_frame.pixels, off_frame.pixels);
    let c = center_bgra(&on_frame);
    assert!(
        c[2] > 240 && c[1] < 15,
        "expected red after re-clear, got BGRA {c:?}"
    );
}

/// Finding 4 regression: under default `VMMATE_TBDR_SPEC=On`, a depth texture that becomes
/// transient (`Purgeable::Empty`) must never have its recovery clear elided.
///
/// Ordering: Clear #1 must execute *before* the purge fires — flushing an out-of-pass clear
/// onto an already-purged texture calls `Texture::wake()` (`draw.rs:533`), which resets it to
/// `NonVolatile` and `tbdrspec::Policy::frame()` (`tbdrspec.rs:849`) does not re-purge an
/// already-transient texture. Warmup runs 3 frames (`MIN_TRANSIENT`) to mark `SHADOW_TEX`
/// transient and arm the purge for the next Present; Clear #1 + `wait_idle` then runs while
/// `SHADOW_TEX` is still resident; a standalone `PRESENT` fires `Purgeable::Empty`; finally
/// the recovery clear + SRV sample runs while `SHADOW_TEX` is purged.
#[test]
fn negative_tb2_transient_depth_purge_does_not_elide() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |elide: bool| {
        let mut rig = make_rig(elide);
        rig.exec.set_tbdr_spec(vmmate_gpucmd::tbdrspec::Mode::On);
        let ones = floats(&[1.0, 1.0, 1.0, 1.0]);
        static SRV_SHADOW: [u32; 1] = [SHADOW_SRV];
        let shadow_ds_clear = DepthAttachment {
            dsv: SHADOW_DSV,
            depth_load: LoadAction::Clear as u32,
            clear_depth: 0.75,
            stencil_load: LoadAction::Load as u32,
            clear_stencil: 0,
        };
        // 3 frames of single-pass shadow depth target never read -> frame 3 marks SHADOW_TEX
        // transient (MIN_TRANSIENT=3) and arms the purge for the next Present.
        for _ in 0..3 {
            rig.exec_cmds::<Any<'_>>(&[
                Cmd::BeginPass {
                    colors: List::Slice(&[]),
                    depth: shadow_ds_clear,
                }
                .into(),
                Cmd::EndPass.into(),
                PRESENT.into(),
            ]);
            rig.frames.clear();
        }
        assert!(
            rig.exec.tbdr_spec_stats().transients >= 1,
            "shadow depth target must be transient after 3 clean frames"
        );
        assert_eq!(
            rig.exec.tbdr_spec_purged(),
            0,
            "purge must not have fired yet"
        );
        // Clear #1 + Fence while SHADOW_TEX is still resident (before Purgeable::Empty fires),
        // then wait_idle so GPU execution finishes cleanly before the purge.
        rig.exec_cmds::<Any<'_>>(&[
            Cmd::ClearDepthStencilView {
                dsv: SHADOW_DSV,
                flags: 1,
                depth: 0.75,
                stencil: 0,
            }
            .into(),
            Cmd::Fence { value: 10 }.into(),
        ]);
        rig.exec.wait_idle(&rig.c);
        // Standalone Present fires spec_frame() -> Purgeable::Empty without touching SHADOW_TEX.
        rig.exec_cmds::<Any<'_>>(&[PRESENT.into()]);
        rig.frames.clear();
        assert_eq!(
            rig.exec.tbdr_spec_purged(),
            1,
            "shadow depth target must be purged before the recovery clear"
        );
        // Recovery identical clear + sample into RT: must not elide over purged pages.
        let mut cmds: Vec<Any<'_>> = vec![
            Cmd::ClearDepthStencilView {
                dsv: SHADOW_DSV,
                flags: 1,
                depth: 0.75,
                stencil: 0,
            }
            .into(),
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_RT),
                depth: DepthAttachment::default(),
            }
            .into(),
        ];
        cmds.extend(sample_into_rt(&SRV_SHADOW, &ones));
        cmds.extend([Any::from(Cmd::EndPass), PRESENT.into()]);
        rig.exec_cmds(&cmds);
        assert_eq!(
            rig.exec.tbdr_spec_purged(),
            0,
            "SRV bind must make the transient depth target resident again"
        );
        assert_eq!(rig.take_errors(), vec![]);
        (rig.stats(), rig.frames.pop().expect("frame"))
    };
    let (_, off_frame) = run(false);
    let (on_stats, on_frame) = run(true);
    assert_eq!(
        on_stats.elided_clears, 0,
        "transient/purged TB2 depth texture must not have clears elided"
    );
    assert_eq!(on_frame.pixels, off_frame.pixels);
    let c = center_bgra(&on_frame);
    assert!(
        c[2] > 170 && c[2] < 210,
        "expected sampled depth ~191, got BGRA {c:?}"
    );
}
