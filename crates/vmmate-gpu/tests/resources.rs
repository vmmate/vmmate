//! Shader resource contracts from the translator (`Translated::resources` / `inputs`):
//! short constant buffers are padded to the declared size, input layouts must match the
//! shader inputs' component types, comparison sampling needs depth textures and
//! comparison samplers.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpu::ExecError;
use vmmate_gpucmd::cmd::{op, *};
use vmmate_gpucmd::{Cmd, Data, List};

const CENTER: [u8; 4] = [51, 51, 153, 255];

/// The canned frame with pixel shader `ps`, pixel cb0 bound by `cb` (replacing the
/// SetConstantBytes); returns the center pixel.
fn frame_with(rig: &mut Rig, ps: u32, cb: Cmd<'_>) -> [u8; 4] {
    let ps_cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let mut cmds = frame_cmds(&ps_cb);
    cmds[1] = Cmd::SetState {
        state: PipelineState { ps, ..state() },
    };
    cmds[5] = cb;
    let before = rig.frames.len();
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    rig.frames[before].px(8, 8)
}

#[test]
fn short_constant_buffers_are_padded_to_the_declared_size() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    // 12 bytes: the shader reads 16 (w padded with 0)
    let short = floats(&[0.4, 0.0, -0.3]);
    let big_ps = pixel_shader_with_cb_size(300); // 4800 bytes: past setBytes' 4 KiB
    rig.exec_cmds(&[
        Cmd::CreateBuffer {
            id: 70,
            desc: BufferDesc {
                size: 12,
                bind_flags: 4,
                ..Default::default()
            },
            init: Data::Inline(&short),
        },
        Cmd::CreateShader {
            id: 71,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&big_ps),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let bytes = Cmd::SetConstantBytes {
        stage: ShaderStage::Pixel,
        slot: 0,
        bytes: &short,
    };
    let buffer = Cmd::SetConstantBuffer {
        stage: ShaderStage::Pixel,
        slot: 0,
        buffer: 70,
        offset: 0,
        size: 0,
    };
    assert_eq!(
        frame_with(&mut rig, PS, bytes),
        CENTER,
        "inline, 16 declared"
    );
    assert_eq!(
        frame_with(&mut rig, PS, buffer),
        CENTER,
        "buffer, 16 declared"
    );
    assert_eq!(
        frame_with(&mut rig, 71, bytes),
        CENTER,
        "inline, 4800 declared"
    );
    assert_eq!(
        frame_with(&mut rig, 71, buffer),
        CENTER,
        "buffer, 4800 declared"
    );
}

/// D3D hands a vertex shader the 32-bit values an element's format produces whatever
/// type the shader declares: R32G32B32A32_UINT data read as a float COLOR is the same
/// bits, so the frame is the float layout's frame (the vertex function variant declares
/// the attribute as the layout feeds it).
#[test]
fn input_layout_class_mismatches_hand_the_shader_the_bits() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let uint_color = [
        ELEMENTS[0],
        InputElement {
            format: 3, // R32G32B32A32_UINT for a float COLOR input
            ..ELEMENTS[1]
        },
    ];
    let vs = vertex_shader();
    rig.exec_cmds(&[Cmd::CreateInputLayout {
        id: 72,
        elements: List::Slice(&uint_color),
        signature: Data::Inline(&vs),
    }]);
    let ps_cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let mut cmds = frame_cmds(&ps_cb);
    cmds[1] = Cmd::SetState {
        state: PipelineState {
            input_layout: 72,
            ..state()
        },
    };
    let before = rig.frames.len();
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.stats().draws, 1);
    let reference = {
        let mut r2 = scene(DXGI_R8G8B8A8_UNORM);
        let n = r2.frames.len();
        r2.exec_cmds(&frame_cmds(&ps_cb));
        r2.frames[n].px(8, 8)
    };
    assert_eq!(rig.frames[before].px(8, 8), reference);
}

// Comparison scene ids.
const DEPTH: u32 = 80;
const DSV: u32 = 81;
const DEPTH_SRV: u32 = 82;
const COMPARE_PS: u32 = 83;
const LESS_SAMPLER: u32 = 84;
const PLAIN_SAMPLER: u32 = 85;
const UV_VB: u32 = 86;
const COLOR_SRV: u32 = 87;

fn compare_rig() -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    // COLOR (0.5, 0.5, 1, 1): the vertex cb0 (1, 1, ref, 1) makes it (u, v, ref)
    #[rustfmt::skip]
    let verts = floats(&[
        -0.5, -0.5,  0.5, 0.5, 1.0, 1.0,
         0.0,  0.5,  0.5, 0.5, 1.0, 1.0,
         0.5, -0.5,  0.5, 0.5, 1.0, 1.0,
    ]);
    let ps = compare_pixel_shader();
    let mut less = sampler_desc(0x80, 3); // COMPARISON_MIN_MAG_MIP_POINT
    less.comparison = 2; // LESS
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: DEPTH,
            desc: Texture2DDesc {
                bind_flags: 0x48, // DEPTH_STENCIL | SHADER_RESOURCE
                ..tex_desc(44, SIZE, SIZE)
            },
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateView {
            id: DSV,
            kind: ViewKind::DepthStencil,
            desc: ViewDesc {
                resource: DEPTH,
                format: 45,
                dimension: 3,
                ..Default::default()
            },
        },
        Cmd::CreateView {
            id: DEPTH_SRV,
            kind: ViewKind::ShaderResource,
            desc: rtv_desc(DEPTH),
        },
        Cmd::CreateView {
            id: COLOR_SRV,
            kind: ViewKind::ShaderResource,
            desc: rtv_desc(RT),
        },
        Cmd::CreateShader {
            id: COMPARE_PS,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps),
        },
        Cmd::CreateSampler {
            id: LESS_SAMPLER,
            desc: less,
        },
        Cmd::CreateSampler {
            id: PLAIN_SAMPLER,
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
        Cmd::ClearDepthStencilView {
            dsv: DSV,
            flags: 1,
            depth: 0.5,
            stencil: 0,
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

/// Compares `reference` against the 0.5 depth; returns the center pixel and errors.
fn compare(rig: &mut Rig, reference: f32, srv: u32, sampler: u32) -> ([u8; 4], Vec<ExecError>) {
    let vbs = [VertexBuffer {
        buffer: UV_VB,
        stride: 24,
        offset: 0,
    }];
    let (srvs, samplers) = ([srv], [sampler]);
    let vs_cb = floats(&[1.0, 1.0, reference, 1.0]);
    let before = rig.frames.len();
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
                ps: COMPARE_PS,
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
            bytes: &vs_cb,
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

#[test]
fn comparison_sampling_reads_depth_textures() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = compare_rig();
    // LESS: reference < stored depth (0.5) -> 1
    assert_eq!(
        compare(&mut rig, 0.25, DEPTH_SRV, LESS_SAMPLER),
        ([255, 255, 255, 255], vec![])
    );
    assert_eq!(
        compare(&mut rig, 0.75, DEPTH_SRV, LESS_SAMPLER),
        ([0, 0, 0, 0], vec![])
    );
    let bad = |what| ExecError::BadValue { op: op::DRAW, what };
    let (_, errors) = compare(&mut rig, 0.25, DEPTH_SRV, PLAIN_SAMPLER);
    assert_eq!(
        errors,
        vec![bad("comparison sampler slot without a comparison sampler")]
    );
    let (_, errors) = compare(&mut rig, 0.25, DEPTH_SRV, 0);
    assert_eq!(
        errors,
        vec![bad("comparison sampler slot without a comparison sampler")]
    );
    let (_, errors) = compare(&mut rig, 0.25, COLOR_SRV, LESS_SAMPLER);
    assert_eq!(
        errors,
        vec![bad("comparison sampling of a non-depth texture")]
    );
    assert_eq!(rig.stats().draws, 2);
}
