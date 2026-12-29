//! Executor tests for persistent pass bindings and mid-pass unbound clears.
//!
//! 1. Bindings survive `BeginPass` under negotiated `Ext::PersistPass { persist: true }`,
//!    even when the second pass targets a different render target (forcing a new Metal
//!    render encoder).
//! 2. A mid-pass clear of an unbound texture that a later draw in the same pass samples
//!    produces the cleared value (both when bound after the clear and when already bound),
//!    while an unrelated mid-pass clear of an unbound texture does not split the open render
//!    encoder.
//! 3. Destroyed objects still held in persisted `Bindings` (VB, shaders, input layout, CB,
//!    SRV, sampler) stay alive safely across `BeginPass` and `Fence`/`BufferPool::collect`
//!    without use-after-free or premature buffer reuse.
//! 4. `Ext::PersistPass` inside an open pass returns `BadValue`, and turning it off resets
//!    bindings and restores per-pass reset semantics.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpu::ExecError;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, Data, Ext, List};

const CENTER: [u8; 4] = [51, 51, 153, 255];
const RED: [u8; 4] = [0, 0, 255, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];

const RT2: u32 = 50;
const RTV2: u32 = 51;

const TEX_A: u32 = 60;
const TEX_B: u32 = 61;
const SRV_A: u32 = 62;
const RTV_A: u32 = 63;
const RTV_B: u32 = 64;
const PS_SAMPLE: u32 = 65;
const UV_VB: u32 = 66;

const DRAW: Cmd<'static> = Cmd::Draw {
    vertex_count: 3,
    instance_count: 1,
    start_vertex: 0,
    start_instance: 0,
};

static COLORS2: [ColorAttachment; 1] = [ColorAttachment {
    rtv: RTV2,
    load: LoadAction::Clear,
    clear: [0.0, 0.0, 1.0, 1.0],
}];

static VBS_UV: [VertexBuffer; 1] = [VertexBuffer {
    buffer: UV_VB,
    stride: 24,
    offset: 0,
}];

fn half(x: f32) -> [Viewport; 1] {
    [Viewport {
        x,
        y: 0.0,
        width: 8.0,
        height: 16.0,
        min_depth: 0.0,
        max_depth: 1.0,
    }]
}

/// Under negotiated persistent-pass mode, graphics bindings (state, viewport, vertex buffers,
/// constant buffers, inline constant bytes) survive `BeginPass` — including when the second
/// pass opens a fresh Metal render encoder on a different render target.
#[test]
fn bindings_survive_begin_pass_under_persist() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.exec_cmds(&[Ext::PersistPass { persist: true }]);
    assert_eq!(rig.take_errors(), vec![]);

    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: RT2,
            desc: tex_desc(DXGI_R8G8B8A8_UNORM, SIZE, SIZE),
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateView {
            id: RTV2,
            kind: ViewKind::RenderTarget,
            desc: rtv_desc(RT2),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);

    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    // Pass 1 establishes all bindings on RT.
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState { state: state() },
        Cmd::SetViewports {
            viewports: List::Slice(&VIEWPORT),
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&VBS),
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Vertex,
            slot: 0,
            buffer: VS_CB,
            offset: 0,
            size: 0,
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &cb,
        },
        DRAW,
        Cmd::EndPass,
        // Pass 2 switches to RT2 (a brand-new Metal render encoder) and draws WITHOUT
        // re-sending SetState, SetViewports, SetVertexBuffers, SetConstantBuffer or
        // SetConstantBytes.
        Cmd::BeginPass {
            colors: List::Slice(&COLORS2),
            depth: DepthAttachment::default(),
        },
        DRAW,
        Cmd::EndPass,
        Cmd::Present {
            texture: RT2,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
    ]);
    assert_eq!(
        rig.take_errors(),
        vec![],
        "pass 2 must reuse persisted bindings without NoState/Unbound errors"
    );
    assert_eq!(rig.stats().draws, 2);
    assert_eq!(
        rig.frames[0].px(8, 8),
        CENTER,
        "pass 2 must render using persisted PSO, VB, CBs and viewport"
    );
}

/// Finding 9 under persist:
/// - A mid-pass clear of an unbound texture (`TEX_A`) that a later draw in the same pass
///   samples MUST execute before that draw so the draw sees the cleared value (both when
///   `SRV_A` is bound after the clear and when `SRV_A` was already bound before the clear).
/// - A mid-pass clear of an unbound texture (`TEX_B`) NOT sampled by the pass must NOT split
///   the open Metal render encoder.
#[test]
fn mid_pass_unbound_clear_sampled_by_later_draw_in_same_pass() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.exec.set_pass_churn(true, true, true);
    rig.exec.set_passopt(true);
    rig.exec_cmds(&[Ext::PersistPass { persist: true }]);
    assert_eq!(rig.take_errors(), vec![]);

    #[rustfmt::skip]
    let verts = floats(&[
        -0.5, -0.5,  0.5, 0.5, 0.0, 1.0,
         0.0,  0.5,  0.5, 0.5, 0.0, 1.0,
         0.5, -0.5,  0.5, 0.5, 0.0, 1.0,
    ]);
    let ps = sampling_pixel_shader();
    // Initial RGBA8 red = [255, 0, 0, 255] -> BGRA presented [0, 0, 255, 255] (RED).
    let init_red: Vec<u8> = [255u8, 0, 0, 255].repeat(16);
    let desc = Texture2DDesc {
        mip_levels: 1,
        ..tex_desc(DXGI_R8G8B8A8_UNORM, 4, 4)
    };
    rig.exec_cmds(&[
        Cmd::CreateBuffer {
            id: UV_VB,
            desc: BufferDesc {
                size: verts.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&verts),
        },
        Cmd::CreateShader {
            id: PS_SAMPLE,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps),
        },
        Cmd::CreateTexture2D {
            id: TEX_A,
            desc,
            row_pitch: 0,
            init: Data::Inline(&init_red),
        },
        Cmd::CreateTexture2D {
            id: TEX_B,
            desc,
            row_pitch: 0,
            init: Data::Inline(&init_red),
        },
        Cmd::CreateView {
            id: SRV_A,
            kind: ViewKind::ShaderResource,
            desc: ViewDesc {
                resource: TEX_A,
                dimension: 4,
                mip_levels: 1,
                ..Default::default()
            },
        },
        Cmd::CreateView {
            id: RTV_A,
            kind: ViewKind::RenderTarget,
            desc: rtv_desc(TEX_A),
        },
        Cmd::CreateView {
            id: RTV_B,
            kind: ViewKind::RenderTarget,
            desc: rtv_desc(TEX_B),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);

    let ones = floats(&[1.0; 4]);
    let left = half(0.0);
    let right = half(8.0);
    let srvs = [SRV_A];

    // Part A: mid-pass clear of unbound TEX_A, then sample TEX_A in the same pass while
    // SRV_A is ALREADY bound (no second SetShaderResources!). Left half sees initial RED;
    // right half must see cleared GREEN.
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
                ps: PS_SAMPLE,
                ..state()
            },
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&VBS_UV),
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
        Cmd::SetViewports {
            viewports: List::Slice(&left),
        },
        DRAW,
        // Mid-pass clear of unbound TEX_A to green.
        Cmd::ClearRenderTargetView {
            rtv: RTV_A,
            color: [0.0, 1.0, 0.0, 1.0],
        },
        Cmd::SetViewports {
            viewports: List::Slice(&right),
        },
        DRAW,
        Cmd::EndPass,
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let f0 = &rig.frames[0];
    assert_eq!(f0.px(4, 8), RED, "left half before mid-pass clear");
    assert_eq!(
        f0.px(12, 8),
        GREEN,
        "right half must observe the mid-pass clear of already-bound SRV_A"
    );

    // Part A2: mid-pass clear of unbound TEX_A followed by explicit SetShaderResources(SRV_A)
    // and draw -> must observe cleared WHITE.
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetViewports {
            viewports: List::Slice(&left),
        },
        DRAW,
        Cmd::ClearRenderTargetView {
            rtv: RTV_A,
            color: [1.0, 1.0, 1.0, 1.0],
        },
        Cmd::SetShaderResources {
            stage: ShaderStage::Pixel,
            start_slot: 0,
            views: List::Slice(&srvs),
        },
        Cmd::SetViewports {
            viewports: List::Slice(&right),
        },
        DRAW,
        Cmd::EndPass,
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let f1 = &rig.frames[1];
    assert_eq!(f1.px(4, 8), GREEN, "left half before second clear");
    assert_eq!(
        f1.px(12, 8),
        WHITE,
        "right half must observe the mid-pass clear after re-binding SRV_A"
    );

    // Part B: mid-pass clear of unrelated unbound TEX_B (never sampled by this pass) must NOT
    // split the open Metal render encoder.
    let enc_before = rig.stats().render_encoders;
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetViewports {
            viewports: List::Slice(&left),
        },
        DRAW,
        Cmd::ClearRenderTargetView {
            rtv: RTV_B,
            color: [0.0, 0.0, 1.0, 1.0],
        },
        Cmd::SetViewports {
            viewports: List::Slice(&right),
        },
        DRAW,
        Cmd::EndPass,
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let enc_delta = rig.stats().render_encoders - enc_before;
    assert_eq!(
        enc_delta, 1,
        "unrelated mid-pass unbound clear must keep the render encoder open (got {enc_delta} encoders)"
    );
}

/// Stale-binding safety: destroying objects (VB, VS, PS, input layout,
/// CB, SRV, texture, sampler) while they remain bound in persisted `Bindings` must keep
/// their `Arc`s alive across `Fence` / `BufferPool::collect` and across a subsequent
/// `BeginPass` on a new render target (new Metal encoder).
#[test]
fn destroyed_objects_stay_alive_in_persisted_bindings_across_passes() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.exec_cmds(&[Ext::PersistPass { persist: true }]);
    assert_eq!(rig.take_errors(), vec![]);

    const SMP: u32 = 70;
    #[rustfmt::skip]
    let verts = floats(&[
        -0.5, -0.5,  0.5, 0.5, 0.0, 1.0,
         0.0,  0.5,  0.5, 0.5, 0.0, 1.0,
         0.5, -0.5,  0.5, 0.5, 0.0, 1.0,
    ]);
    let ps = sampling_pixel_shader();
    // Initial RGBA8 green = [0, 255, 0, 255] -> presented BGRA GREEN.
    let init_green: Vec<u8> = [0u8, 255, 0, 255].repeat(16);
    let desc = Texture2DDesc {
        mip_levels: 1,
        ..tex_desc(DXGI_R8G8B8A8_UNORM, 4, 4)
    };
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: RT2,
            desc: tex_desc(DXGI_R8G8B8A8_UNORM, SIZE, SIZE),
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateView {
            id: RTV2,
            kind: ViewKind::RenderTarget,
            desc: rtv_desc(RT2),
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
        Cmd::CreateShader {
            id: PS_SAMPLE,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps),
        },
        Cmd::CreateTexture2D {
            id: TEX_A,
            desc,
            row_pitch: 0,
            init: Data::Inline(&init_green),
        },
        Cmd::CreateView {
            id: SRV_A,
            kind: ViewKind::ShaderResource,
            desc: ViewDesc {
                resource: TEX_A,
                dimension: 4,
                mip_levels: 1,
                ..Default::default()
            },
        },
        Cmd::CreateSampler {
            id: SMP,
            desc: SamplerDesc {
                filter: 0x15,
                address: [3; 3],
                max_anisotropy: 1,
                comparison: 1,
                border: [0.0; 4],
                min_lod: 0.0,
                max_lod: f32::MAX,
                ..Default::default()
            },
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);

    let ones = floats(&[1.0; 4]);
    let srvs = [SRV_A];
    let smps = [SMP];
    // Pass 1 binds all objects and draws.
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
                ps: PS_SAMPLE,
                ..state()
            },
        },
        Cmd::SetViewports {
            viewports: List::Slice(&VIEWPORT),
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&VBS_UV),
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Vertex,
            slot: 0,
            buffer: VS_CB,
            offset: 0,
            size: 0,
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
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
            samplers: List::Slice(&smps),
        },
        DRAW,
        Cmd::EndPass,
        // Destroy every bound object + push a fence to exercise BufferPool::collect / retire.
        Cmd::Destroy { id: UV_VB },
        Cmd::Destroy { id: VS },
        Cmd::Destroy { id: PS_SAMPLE },
        Cmd::Destroy { id: LAYOUT },
        Cmd::Destroy { id: VS_CB },
        Cmd::Destroy { id: SRV_A },
        Cmd::Destroy { id: TEX_A },
        Cmd::Destroy { id: SMP },
        Cmd::Fence { value: 1 },
    ]);
    assert_eq!(rig.take_errors(), vec![]);

    // Create a new buffer of the same size as UV_VB and overwrite it with junk:
    // BufferPool must NOT have recycled UV_VB's Arc while Bindings still holds it.
    const OTHER_BUF: u32 = 71;
    let junk = vec![0x00u8; verts.len()];
    rig.exec_cmds(&[Cmd::CreateBuffer {
        id: OTHER_BUF,
        desc: BufferDesc {
            size: verts.len() as u32,
            bind_flags: 1,
            ..Default::default()
        },
        init: Data::Inline(&junk),
    }]);

    // Pass 2 opens a new Metal encoder on RT2 and draws using ONLY the persisted bindings
    // whose object IDs have all been destroyed.
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS2),
            depth: DepthAttachment::default(),
        },
        DRAW,
        Cmd::EndPass,
        Cmd::Present {
            texture: RT2,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        rig.frames[0].px(8, 8),
        GREEN,
        "persisted destroyed bindings must stay alive and render exact GREEN in pass 2"
    );
}

/// Protocol contract checks: `Ext::PersistPass` inside an open pass returns `BadValue`, and
/// `Ext::PersistPass { persist: false }` outside a pass resets bindings and restores
/// self-contained pass boundaries.
#[test]
fn persist_pass_contract_in_pass_error_and_turn_off() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.exec_cmds(&[Ext::PersistPass { persist: true }]);
    assert_eq!(rig.take_errors(), vec![]);

    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState { state: state() },
        Cmd::SetViewports {
            viewports: List::Slice(&VIEWPORT),
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&VBS),
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Vertex,
            slot: 0,
            buffer: VS_CB,
            offset: 0,
            size: 0,
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &cb,
        },
    ]);
    // Inside an open pass: must fail with BadValue.
    rig.exec_cmds(&[Ext::PersistPass { persist: false }]);
    let errs = rig.take_errors();
    assert!(
        matches!(errs.as_slice(), [ExecError::BadValue { .. }]),
        "PersistPass inside an open pass must return BadValue, got {errs:?}"
    );
    // Close the pass, turn persist off, then begin a new pass without SetState: draw must
    // fail with NoState (bindings were reset).
    rig.exec_cmds(&[Cmd::EndPass]);
    rig.exec_cmds(&[Ext::PersistPass { persist: false }]);
    assert_eq!(rig.take_errors(), vec![]);
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        DRAW,
        Cmd::EndPass,
    ]);
    let errs = rig.take_errors();
    assert!(
        matches!(errs.as_slice(), [ExecError::NoState { .. }]),
        "after PersistPass(false), BeginPass must start with no state, got {errs:?}"
    );
}

/// Regression test (Turn 5 item 1): pass 1 draws with a small left-half viewport under
/// `Ext::PersistPass { persist: true }`; then (A) `ClearState` (`Ext::PersistPass { persist: true }`
/// reset) and (B) `RSSetViewports(0, NULL)` across a merged pass on the same RTV must both
/// restore the full target viewport so pass 2 covers both halves of the render target.
#[test]
fn merged_pass_after_clear_state_or_null_viewport_covers_full_target() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.exec.set_passopt(true);
    rig.exec_cmds(&[Ext::PersistPass { persist: true }]);
    assert_eq!(rig.take_errors(), vec![]);

    const PS_CONST: u32 = 67;
    #[rustfmt::skip]
    let ps_color = container(&[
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
                0x0400_0059, 0x0020_8e46, 0, 1,
                0x0600_0036, 0x0010_20f2, 0, 0x0020_8e46, 0, 0,
                0x0100_003e,
            ]),
        ),
    ]);
    rig.exec_cmds(&[Cmd::CreateShader {
        id: PS_CONST,
        stage: ShaderStage::Pixel,
        dxbc: Data::Inline(&ps_color),
    }]);
    assert_eq!(rig.take_errors(), vec![]);

    let small_vp = [Viewport {
        x: 0.0,
        y: 0.0,
        width: 8.0,
        height: 16.0,
        min_depth: 0.0,
        max_depth: 1.0,
    }];
    let red = floats(&[1.0, 0.0, 0.0, 1.0]);
    let green = floats(&[0.0, 1.0, 0.0, 1.0]);
    let blue = floats(&[0.0, 0.0, 1.0, 1.0]);
    let load_colors = [ColorAttachment {
        rtv: RTV,
        load: LoadAction::Load,
        clear: [0.0; 4],
    }];

    // --- Sub-case A: small viewport -> ClearState (PersistPass(true) reset) -> pass 2 with no
    // SetViewports must cover the full 16x16 target, not stay clipped to the left 8x16 half. ---
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
                ps: PS_CONST,
                ..state()
            },
        },
        Cmd::SetViewports {
            viewports: List::Slice(&small_vp),
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&VBS),
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Vertex,
            slot: 0,
            buffer: VS_CB,
            offset: 0,
            size: 0,
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &red,
        },
        DRAW,
        Cmd::EndPass,
    ]);
    // ClearState emits PersistPass(true) outside the pass (ends lingering encoder, resets state).
    rig.exec_cmds(&[Ext::PersistPass { persist: true }]);
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&load_colors),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
                ps: PS_CONST,
                ..state()
            },
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&VBS),
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Vertex,
            slot: 0,
            buffer: VS_CB,
            offset: 0,
            size: 0,
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &green,
        },
        DRAW,
        Cmd::EndPass,
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    // Under `small_vp` (x in [0..8)), pixels with x >= 8 cannot be hit. Under the restored
    // full 16x16 viewport, the centered triangle covers both (8, 8) and (10, 10) in the right half!
    assert_eq!(
        rig.frames[0].px(8, 8),
        GREEN,
        "ClearState pass 2 center (8, 8) must cover full target (GREEN, not stale small viewport)"
    );
    assert_eq!(
        rig.frames[0].px(10, 10),
        GREEN,
        "ClearState pass 2 right half (10, 10) must cover full target (GREEN)"
    );

    // --- Sub-case B: small viewport -> EndPass -> merged pass 2 on same RTV with
    // RSSetViewports(0, NULL) (empty SetViewports) must merge AND cover the full 16x16 target. ---
    let merges_before = rig.stats().merged_passes;
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetViewports {
            viewports: List::Slice(&small_vp),
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &blue,
        },
        DRAW,
        Cmd::EndPass,
        // Merged pass on same RTV (load-only), then empty SetViewports (RSSetViewports(0, NULL)).
        Cmd::BeginPass {
            colors: List::Slice(&load_colors),
            depth: DepthAttachment::default(),
        },
        Cmd::SetViewports {
            viewports: List::Slice(&[]),
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &green,
        },
        DRAW,
        Cmd::EndPass,
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    assert!(
        rig.stats().merged_passes > merges_before,
        "pass 2 on the same RTV must merge into pass 1's lingering encoder"
    );
    assert_eq!(
        rig.frames[1].px(8, 8),
        GREEN,
        "null-viewport merged pass center (8, 8) must cover full target (GREEN, not clipped to 8x16)"
    );
    assert_eq!(
        rig.frames[1].px(10, 10),
        GREEN,
        "null-viewport merged pass right half (10, 10) must cover full target (GREEN)"
    );
}
