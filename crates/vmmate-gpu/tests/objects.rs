//! Object table: create and destroy every kind, id rules, and the shader cache.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpu::ExecError;
use vmmate_gpucmd::cmd::{op, *};
use vmmate_gpucmd::{Cmd, Data};

#[test]
fn creates_and_destroys_every_object_kind() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    assert_eq!(rig.exec.object_count(), 7);
    let pixels: Vec<u8> = (0..4 * 4 * 4).map(|i| i as u8).collect();
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: 20,
            desc: tex_desc(DXGI_B8G8R8A8_UNORM, 4, 4),
            row_pitch: 16,
            init: Data::Inline(&pixels),
        },
        Cmd::CreateView {
            id: 21,
            kind: ViewKind::ShaderResource,
            desc: rtv_desc(20),
        },
        Cmd::CreateBlendState {
            id: 22,
            desc: BlendDesc::default(),
        },
        Cmd::CreateRasterizerState {
            id: 23,
            desc: RasterizerDesc {
                fill: 3, // SOLID
                cull: 3, // BACK
                depth_clip: true,
                ..Default::default()
            },
        },
        Cmd::CreateDepthStencilState {
            id: 24,
            desc: DepthStencilDesc::default(),
        },
        Cmd::CreateSampler {
            id: 25,
            desc: sampler_desc(0x15, 3), // MIN_MAG_MIP_LINEAR, CLAMP
        },
        Cmd::CreateBuffer {
            id: 26,
            desc: BufferDesc {
                size: 256,
                ..Default::default()
            },
            init: Data::None,
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.exec.object_count(), 14);

    let ids = [
        VB, VS, PS, LAYOUT, RT, RTV, VS_CB, 20, 21, 22, 23, 24, 25, 26,
    ];
    let destroys: Vec<Cmd> = ids.iter().map(|&id| Cmd::Destroy { id }).collect();
    assert_eq!(rig.exec_cmds(&destroys), 14);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.exec.object_count(), 0);
    assert_eq!(rig.stats().errors, 0);
}

#[test]
fn id_rules_are_enforced() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let buf = |id| Cmd::CreateBuffer {
        id,
        desc: BufferDesc {
            size: 16,
            ..Default::default()
        },
        init: Data::None,
    };
    rig.exec_cmds(&[
        buf(VB),
        buf(0),
        Cmd::Destroy { id: 999 },
        Cmd::Destroy { id: 30 },
        buf(30),
        Cmd::Destroy { id: 30 },
        buf(30), // ids may be reused after Destroy
    ]);
    let op = op::CREATE_BUFFER;
    assert_eq!(
        rig.take_errors(),
        vec![
            ExecError::DuplicateId { op, id: VB },
            ExecError::BadValue {
                op,
                what: "object id 0"
            },
            ExecError::UnknownId {
                op: op::DESTROY,
                id: 999
            },
            ExecError::UnknownId {
                op: op::DESTROY,
                id: 30
            },
        ]
    );
    assert_eq!(rig.exec.object_count(), 8);
}

#[test]
fn shader_cache_compiles_identical_dxbc_once() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    wait_translated(&rig, 2);
    let s = rig.stats();
    assert_eq!((s.shaders_compiled, s.shader_cache_hits), (2, 0));
    let (vs, ps) = (vertex_shader(), pixel_shader());
    rig.exec_cmds(&[
        Cmd::CreateShader {
            id: 40,
            stage: ShaderStage::Vertex,
            dxbc: Data::Inline(&vs),
        },
        Cmd::CreateShader {
            id: 41,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps),
        },
        Cmd::Destroy { id: VS },
        Cmd::CreateShader {
            id: VS,
            stage: ShaderStage::Vertex,
            dxbc: Data::Inline(&vs),
        },
        // Same bytes, wrong declared stage: rejected without compiling.
        Cmd::CreateShader {
            id: 42,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&vs),
        },
    ]);
    let s = rig.stats();
    assert_eq!((s.shaders_compiled, s.shader_cache_hits), (2, 4));
    assert_eq!(rig.exec.shader_cache_len(), 2);
    let errs = rig.take_errors();
    assert!(
        matches!(&errs[..], [ExecError::Shader { id: 42, .. }]),
        "{errs:?}"
    );

    // Garbage bytecode fails once; the failure is cached too.
    let junk = b"DXBC but not really".to_vec();
    let create = |id| Cmd::CreateShader {
        id,
        stage: ShaderStage::Vertex,
        dxbc: Data::Inline(&junk),
    };
    rig.exec_cmds(&[create(50), create(51)]);
    let errs = rig.take_errors();
    assert!(
        matches!(
            &errs[..],
            [
                ExecError::Shader { id: 50, .. },
                ExecError::Shader { id: 51, .. }
            ]
        ),
        "{errs:?}"
    );
    assert_eq!(rig.stats().shaders_compiled, 2);
    assert_eq!(rig.exec.shader_cache_len(), 3);
}

#[test]
fn heap_data_is_bounds_checked() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = Rig::new();
    rig.heap = (0..64u8).collect();
    let buf = |id, offset, len| Cmd::CreateBuffer {
        id,
        desc: BufferDesc {
            size: 16,
            ..Default::default()
        },
        init: Data::Heap { offset, len },
    };
    rig.exec_cmds(&[
        buf(1, 48, 16),
        buf(2, 56, 16),
        buf(3, u64::MAX, 2),
        buf(4, 0, 8),
    ]);
    let op = op::CREATE_BUFFER;
    assert_eq!(
        rig.take_errors(),
        vec![
            ExecError::BadValue {
                op,
                what: "data range outside the upload heap"
            },
            ExecError::BadValue {
                op,
                what: "data range outside the upload heap"
            },
            ExecError::BadValue {
                op,
                what: "initial data shorter than the buffer"
            },
        ]
    );
    assert_eq!(rig.exec.object_count(), 1);
}

/// Shaders compile lazily: creating many translates them (errors and metadata are
/// immediate) but compiles none; the first pipeline that needs one compiles it.
#[test]
fn shaders_compile_at_first_use() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = classic_scene(DXGI_R8G8B8A8_UNORM);
    let shaders: Vec<Vec<u8>> = (2..40).map(pixel_shader_with_cb_size).collect();
    let cmds: Vec<Cmd<'_>> = shaders
        .iter()
        .enumerate()
        .map(|(i, dxbc)| Cmd::CreateShader {
            id: 100 + i as u32,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(dxbc),
        })
        .collect();
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    wait_translated(&rig, 2 + 38);
    let s = rig.stats();
    assert_eq!(
        (s.shaders_compiled, s.shader_compile_us),
        (2 + 38, 0),
        "translated only"
    );
    let ps_cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let mut frame = frame_cmds(&ps_cb);
    frame[1] = Cmd::SetState {
        state: PipelineState {
            ps: 100 + 37,
            ..state()
        },
    };
    rig.exec_cmds(&frame);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        rig.frames.pop().unwrap().px(8, 8),
        [51, 51, 153, 255],
        "drawn with the late shader"
    );
    let s = rig.stats();
    assert!(s.shader_compile_us > 0 && s.pipeline_build_us >= s.shader_compile_us);
}
