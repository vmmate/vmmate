//! Blend states, write masks and the blend factor through the ring.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpu::ExecError;
use vmmate_gpucmd::cmd::{op, *};
use vmmate_gpucmd::{Cmd, Ext, List};

const ADDITIVE: u32 = 50;
const BY_FACTOR: u32 = 51;
const GREEN_ONLY: u32 = 52;

fn rt(enable: bool, src: u8, dst: u8, write_mask: u8) -> RtBlend {
    RtBlend {
        enable,
        src,
        dst,
        op: 1, // ADD
        src_alpha: 2,
        dst_alpha: 1,
        op_alpha: 1,
        write_mask,
    }
}

/// Blend states with only RenderTarget[0] set (IndependentBlendEnable FALSE).
fn desc(t: RtBlend) -> BlendDesc {
    BlendDesc {
        targets: [
            t,
            RtBlend::default(),
            RtBlend::default(),
            RtBlend::default(),
            RtBlend::default(),
            RtBlend::default(),
            RtBlend::default(),
            RtBlend::default(),
        ],
        ..Default::default()
    }
}

fn blend_states() -> Vec<Cmd<'static>> {
    vec![
        Cmd::CreateBlendState {
            id: ADDITIVE,
            desc: desc(rt(true, 2, 2, 0xf)), // ONE, ONE
        },
        Cmd::CreateBlendState {
            id: BY_FACTOR,
            desc: desc(rt(true, 14, 1, 0xf)), // BLEND_FACTOR, ZERO
        },
        Cmd::CreateBlendState {
            id: GREEN_ONLY,
            desc: desc(rt(false, 0, 0, 2)), // no blending, write green only
        },
    ]
}

fn rig() -> Rig {
    let mut rig = classic_scene(DXGI_R8G8B8A8_UNORM);
    rig.exec_cmds(&blend_states());
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

/// The canned frame (source colour (0.2, 0.2, 0.2, 1) over the blue clear) with blend
/// state `blend` and, if given, a blend factor. Returns the center pixel (BGRA).
fn frame(rig: &mut Rig, blend: u32, factor: Option<[f32; 4]>) -> [u8; 4] {
    let ps_cb = floats(&[0.0, 0.0, -0.3, 0.0]);
    let mut cmds = frame_cmds(&ps_cb);
    cmds[1] = Cmd::SetState {
        state: PipelineState { blend, ..state() },
    };
    if let Some(blend_factor) = factor {
        cmds.insert(
            2,
            Cmd::SetDynamic {
                state: DynamicState {
                    blend_factor,
                    stencil_ref: 0,
                },
            },
        );
    }
    let before = rig.frames.len();
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    rig.frames[before].px(8, 8)
}

#[test]
fn blend_states_give_exact_colours() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    assert_eq!(
        frame(&mut rig, 0, None),
        [51, 51, 51, 255],
        "default: replace"
    );
    // (0.2, 0.2, 0.2) + (0, 0, 1) -> blue clamps at 1
    assert_eq!(frame(&mut rig, ADDITIVE, None), [255, 51, 51, 255]);
    // src * (1, 0, 1, 1)
    assert_eq!(
        frame(&mut rig, BY_FACTOR, Some([1.0, 0.0, 1.0, 1.0])),
        [51, 0, 51, 255]
    );
    // the next pass starts from D3D's default factor (1, 1, 1, 1)
    assert_eq!(frame(&mut rig, BY_FACTOR, None), [51, 51, 51, 255]);
    // green written, red/blue keep the clear (0, 0, 1)
    assert_eq!(frame(&mut rig, GREEN_ONLY, None), [255, 51, 0, 255]);
    assert_eq!(rig.stats().pipelines_built, 4);
}

/// Every blend change between frames binds its own pipeline, built once per key and then
/// found in the cache (one lookup a change with the `pipeonce` cut): going back to a state
/// draws with its pipeline again, never with the one bound before it.
#[test]
fn pipeline_changes_and_returns_bind_the_right_pipeline() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let replace = [51, 51, 51, 255];
    let additive = [255, 51, 51, 255];
    let green = [255, 51, 0, 255];
    let seq = [
        (0, replace),
        (ADDITIVE, additive),
        (0, replace),
        (GREEN_ONLY, green),
        (ADDITIVE, additive),
        (GREEN_ONLY, green),
        (0, replace),
        (0, replace),
    ];
    let before = rig.stats();
    for (i, (blend, want)) in seq.into_iter().enumerate() {
        assert_eq!(
            frame(&mut rig, blend, None),
            want,
            "frame {i} blend {blend}"
        );
    }
    let s = rig.stats();
    assert_eq!(
        s.pipelines_built - before.pipelines_built,
        3,
        "one build per key"
    );
    assert_eq!(
        s.pipeline_cache_hits - before.pipeline_cache_hits,
        5,
        "every later use of a key is one cache hit"
    );
}

#[test]
fn bad_blend_descs_are_rejected() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let mut independent = desc(rt(true, 2, 2, 0xf));
    independent.independent_blend = true;
    independent.targets[3] = rt(true, 20, 2, 0xf); // 20 is not a D3D11_BLEND
    let mut bad_op = rt(true, 2, 2, 0xf);
    bad_op.op = 6;
    rig.exec_cmds(&[
        Cmd::CreateBlendState {
            id: 60,
            desc: independent,
        },
        Cmd::CreateBlendState {
            id: 61,
            desc: desc(bad_op),
        },
        // disabled targets are not checked; without IndependentBlendEnable only [0] is
        Cmd::CreateBlendState {
            id: 62,
            desc: BlendDesc {
                targets: [rt(false, 0, 0, 0xf); 8],
                ..desc(rt(true, 2, 2, 0xf))
            },
        },
        Cmd::SetDynamic {
            state: DynamicState {
                blend_factor: [f32::NAN; 4],
                stencil_ref: 0,
            },
        },
    ]);
    let bad = |op, what| ExecError::BadValue { op, what };
    assert_eq!(
        rig.take_errors(),
        vec![
            bad(op::CREATE_BLEND_STATE, "blend factor"),
            bad(op::CREATE_BLEND_STATE, "blend operation"),
            bad(op::SET_DYNAMIC, "blend factor"),
        ]
    );
    assert_eq!(frame(&mut rig, 62, None), [51, 51, 51, 255]);
}

/// Dual-source blending: SRC1_COLOR names the pixel shader's SV_Target1 (Metal
/// `[[color(0), index(1)]]`, a pixel function variant). ps: o0 = (1, 0.5, 0, 1),
/// o1 = (0.5, 0.5, 0.5, 1); blend ONE + SRC1_COLOR over the blue clear.
#[test]
fn dual_source_blending_uses_sv_target1() {
    vmmate_gpulock::gpu_test_guard!();
    dual_source(rig());
}

/// The same draw with start-up pipelines on (`VMMATE_STARTUP_PIPELINES`, on since the all-on
/// build): a first key asks for its Metal 4 base, and a dual-source part stays classic (AGX aborted
/// the process building its base).
#[test]
fn dual_source_blending_with_startup_pipelines() {
    vmmate_gpulock::gpu_test_guard!();
    let mut r = rig();
    r.exec.set_startup_pipelines(true);
    dual_source(r);
}

fn dual_source(mut rig: Rig) {
    use vmmate_dxbc::ShaderKind::Pixel;
    use vmmate_dxbc::asm::*;
    let mut a = Asm::new(Pixel, 4, 0);
    a.ins("mov", &[o(0, "xyzw"), Opnd::immf([1.0, 0.5, 0.0, 1.0])])
        .ins("mov", &[o(1, "xyzw"), Opnd::immf([0.5, 0.5, 0.5, 1.0])])
        .ins("ret", &[]);
    let ps = shader(
        &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
        &[
            Sig::f("SV_Target", 0, 0, 0, 0xf),
            Sig::f("SV_Target", 1, 0, 1, 0xf),
        ],
        &a,
    );
    const DUAL_PS: u32 = 70;
    const DUAL: u32 = 71;
    rig.exec_cmds(&[
        Cmd::CreateShader {
            id: DUAL_PS,
            stage: ShaderStage::Pixel,
            dxbc: vmmate_gpucmd::Data::Inline(&ps),
        },
        Cmd::CreateBlendState {
            id: DUAL,
            desc: desc(rt(true, 2, 16, 0xf)), // ONE, SRC1_COLOR
        },
    ]);
    let ps_cb = floats(&[0.0; 4]);
    let mut cmds = frame_cmds(&ps_cb);
    cmds[1] = Cmd::SetState {
        state: PipelineState {
            blend: DUAL,
            ps: DUAL_PS,
            ..state()
        },
    };
    let before = rig.frames.len();
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    // (1, 0.5, 0) + (0, 0, 1) * (0.5, 0.5, 0.5) = (1, 0.5, 0.5); BGRA
    assert_eq!(rig.frames[before].px(8, 8), [128, 128, 255, 255]);
}

/// A8_UNORM render targets stored as R8 (vmmate-d3d `VMMATE_D3D_A8_R8`, `format::a8_blend`):
/// the derived blend state carries `blend_ext::ALPHA_TO_RED`, so the pixel function writes its
/// alpha into the R8 attachment's red, blended with the alpha blend moved to colour.
/// ps: (0.4, 0.2, 0.5, 0.2) over an R8 target cleared to 0.6 (the A8 clear's alpha): its red
/// differs from the clear, so a draw that lands red instead of alpha shows.
#[test]
fn a8_as_r8_target_takes_the_pixel_alpha_with_blending() {
    vmmate_gpulock::gpu_test_guard!();
    use vmmate_gpucmd::cmd::blend_ext::ALPHA_TO_RED;
    const DXGI_R8_UNORM: u32 = 61;
    const OFF: u64 = 0;
    const REPLACE: u32 = 80;
    const OVER: u32 = 81;
    const RGB_ONLY: u32 = 82;
    const RED_NO_SWAP: u32 = 83;
    let a8 = |enable, src, dst, write_mask| {
        let mut d = desc(rt(enable, src, dst, write_mask));
        d.independent_blend = true;
        d
    };
    let mut rig = scene(DXGI_R8_UNORM);
    rig.heap = vec![0; 4 << 20];
    rig.exec_cmds(&[
        Cmd::CreateBlendState {
            id: REPLACE,
            desc: a8(false, 2, 1, 1 | ALPHA_TO_RED),
        },
        // SRC_ALPHA, INV_SRC_ALPHA: the app's alpha blend, moved to colour
        Cmd::CreateBlendState {
            id: OVER,
            desc: a8(true, 5, 6, 1 | ALPHA_TO_RED),
        },
        // RenderTargetWriteMask RGB on an A8 target: nothing written
        Cmd::CreateBlendState {
            id: RGB_ONLY,
            desc: a8(false, 2, 1, ALPHA_TO_RED),
        },
        // without the bit the pixel function's red lands (the executor before 1.23)
        Cmd::CreateBlendState {
            id: RED_NO_SWAP,
            desc: a8(false, 2, 1, 1),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let clear = [ColorAttachment {
        rtv: RTV,
        load: LoadAction::Clear,
        clear: [0.6, 0.0, 0.0, 0.0],
    }];
    let center = |rig: &mut Rig, blend: u32| {
        // canned colour (0.2, 0.2, 0.5, 1) + ps cb0
        let ps_cb = floats(&[0.2, 0.0, 0.0, -0.8]);
        let mut cmds = frame_cmds(&ps_cb);
        cmds[0] = Cmd::BeginPass {
            colors: List::Slice(&clear),
            depth: DepthAttachment::default(),
        };
        cmds[1] = Cmd::SetState {
            state: PipelineState {
                blend,
                rt_formats: [DXGI_R8_UNORM, 0, 0, 0, 0, 0, 0, 0],
                ..state()
            },
        };
        cmds.pop(); // Present (R8 is not a swap chain format)
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![]);
        let len = u64::from(SIZE * SIZE);
        let range = OFF as usize..(OFF + len) as usize;
        rig.heap[range.clone()].fill(0xcd);
        let fence = rig.p.completed_fence() + 1;
        rig.exec_cmds(&[Ext::Readback {
            resource: RT,
            subresource: 0,
            src_box: None,
            offset: OFF,
            len,
            row_pitch: 0,
            depth_pitch: 0,
        }]);
        rig.exec_cmds(&[Cmd::Fence { value: fence }]);
        assert_eq!(rig.take_errors(), vec![]);
        assert_eq!(rig.p.completed_fence(), fence);
        rig.heap[OFF as usize + (8 * SIZE + 8) as usize]
    };
    let near = |got: u8, want: u8| got.abs_diff(want) <= 1;
    assert_eq!(center(&mut rig, REPLACE), 51, "alpha 0.2 in red");
    // 0.2 * 0.2 + 0.6 * (1 - 0.2) = 0.52
    let over = center(&mut rig, OVER);
    assert!(near(over, 133), "{over}");
    assert_eq!(center(&mut rig, RGB_ONLY), 153, "the clear's 0.6 kept");
    assert_eq!(
        center(&mut rig, RED_NO_SWAP),
        102,
        "red 0.4 without the variant"
    );
}

/// The same A8-as-R8 target with a DXIL pixel shader (Direct3D 12 replays through the D3D11
/// context): vmmate-dxil's `alpha_to_red` variant writes the alpha into red. Shaders:
/// crates/vmmate-dxil/tests/gs/gpu.hlsl (vs_main: colour * cb0, ps_main: the colour); the
/// triangle's colour is (0.4, 0.2, 0.5, 0.2) over an R8 target cleared to 0.6.
#[test]
fn a8_as_r8_target_takes_the_dxil_pixel_alpha_with_blending() {
    vmmate_gpulock::gpu_test_guard!();
    use vmmate_gpucmd::Data;
    use vmmate_gpucmd::cmd::blend_ext::ALPHA_TO_RED;
    const DXGI_R8_UNORM: u32 = 61;
    const OFF: u64 = 0;
    const DVS: u32 = 90;
    const DPS: u32 = 91;
    const DLAYOUT: u32 = 92;
    const A8_VB: u32 = 93;
    const REPLACE: u32 = 94;
    const OVER: u32 = 95;
    const RED_NO_SWAP: u32 = 96;
    let cso = |name: &str| {
        let p = format!(
            "{}/../vmmate-dxil/tests/gs/gpu-{name}.cso",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read(&p).unwrap_or_else(|e| panic!("{p}: {e}"))
    };
    let (vs, ps) = (cso("vs"), cso("ps"));
    #[rustfmt::skip]
    let verts = floats(&[
        -0.5, -0.5,  0.4, 0.2, 0.5, 0.2,
         0.0,  0.5,  0.4, 0.2, 0.5, 0.2,
         0.5, -0.5,  0.4, 0.2, 0.5, 0.2,
    ]);
    let a8 = |enable, src, dst, write_mask| {
        let mut d = desc(rt(enable, src, dst, write_mask));
        d.independent_blend = true;
        d
    };
    let mut rig = scene(DXGI_R8_UNORM);
    rig.heap = vec![0; 4 << 20];
    rig.exec_cmds(&[
        Cmd::CreateShader {
            id: DVS,
            stage: ShaderStage::Vertex,
            dxbc: Data::Inline(&vs),
        },
        Cmd::CreateShader {
            id: DPS,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps),
        },
        Cmd::CreateInputLayout {
            id: DLAYOUT,
            elements: List::Slice(&ELEMENTS),
            signature: Data::Inline(&vs),
        },
        Cmd::CreateBuffer {
            id: A8_VB,
            desc: BufferDesc {
                size: verts.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&verts),
        },
        Cmd::CreateBlendState {
            id: REPLACE,
            desc: a8(false, 2, 1, 1 | ALPHA_TO_RED),
        },
        // SRC_ALPHA, INV_SRC_ALPHA: the app's alpha blend, moved to colour
        Cmd::CreateBlendState {
            id: OVER,
            desc: a8(true, 5, 6, 1 | ALPHA_TO_RED),
        },
        // without the bit the pixel function's red lands
        Cmd::CreateBlendState {
            id: RED_NO_SWAP,
            desc: a8(false, 2, 1, 1),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let clear = [ColorAttachment {
        rtv: RTV,
        load: LoadAction::Clear,
        clear: [0.6, 0.0, 0.0, 0.0],
    }];
    let vbs = [VertexBuffer {
        buffer: A8_VB,
        stride: 24,
        offset: 0,
    }];
    let ones = floats(&[1.0; 4]);
    let center = |rig: &mut Rig, blend: u32| {
        rig.exec_cmds(&[
            Cmd::BeginPass {
                colors: List::Slice(&clear),
                depth: DepthAttachment::default(),
            },
            Cmd::SetState {
                state: PipelineState {
                    vs: DVS,
                    ps: DPS,
                    input_layout: DLAYOUT,
                    blend,
                    rt_formats: [DXGI_R8_UNORM, 0, 0, 0, 0, 0, 0, 0],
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
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::EndPass,
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let len = u64::from(SIZE * SIZE);
        let range = OFF as usize..(OFF + len) as usize;
        rig.heap[range.clone()].fill(0xcd);
        let fence = rig.p.completed_fence() + 1;
        rig.exec_cmds(&[Ext::Readback {
            resource: RT,
            subresource: 0,
            src_box: None,
            offset: OFF,
            len,
            row_pitch: 0,
            depth_pitch: 0,
        }]);
        rig.exec_cmds(&[Cmd::Fence { value: fence }]);
        assert_eq!(rig.take_errors(), vec![]);
        assert_eq!(rig.p.completed_fence(), fence);
        rig.heap[OFF as usize + (8 * SIZE + 8) as usize]
    };
    let near = |got: u8, want: u8| got.abs_diff(want) <= 1;
    assert_eq!(center(&mut rig, REPLACE), 51, "alpha 0.2 in red");
    // 0.2 * 0.2 + 0.6 * (1 - 0.2) = 0.52
    let over = center(&mut rig, OVER);
    assert!(near(over, 133), "{over}");
    assert_eq!(
        center(&mut rig, RED_NO_SWAP),
        102,
        "red 0.4 without the variant"
    );
}

/// `VMMATE_MTL4_PIPELINES` on, the default (zero-stutter.md SP1b): four blend states of one shader pair. The
/// part's first key builds classic, the second classic too and queues the part's base on a worker;
/// once the base is built the other two specialise it on the draw thread. Every frame has the
/// classic executor's colours.
#[test]
fn metal4_specialised_pipelines_give_the_classic_colours() {
    vmmate_gpulock::gpu_test_guard!();
    let mut on = Rig::new();
    on.classic_compile();
    if !on.exec.set_mtl4_pipelines(true) {
        eprintln!("no MTL4Compiler on this system: skipped");
        return;
    }
    let (verts, vs, ps) = (triangle(), vertex_shader(), pixel_shader());
    let vs_cb = floats(&[0.5, 1.0, 1.0, 1.0]);
    on.exec_cmds(&setup_cmds(&verts, &vs, &ps, &vs_cb, DXGI_R8G8B8A8_UNORM));
    on.exec_cmds(&blend_states());
    assert_eq!(on.take_errors(), vec![]);
    let mut off = rig();
    let cases: [(u32, Option<[f32; 4]>); 4] = [
        (0, None),
        (ADDITIVE, None),
        (BY_FACTOR, Some([1.0, 0.0, 1.0, 1.0])),
        (GREEN_ONLY, None),
    ];
    for &(b, f) in &cases[..2] {
        assert_eq!(frame(&mut on, b, f), frame(&mut off, b, f), "blend {b}");
    }
    let t = std::time::Instant::now();
    while on.stats().pipe_unspec_builds == 0 && t.elapsed() < std::time::Duration::from_secs(20) {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    for &(b, f) in &cases[2..] {
        assert_eq!(frame(&mut on, b, f), frame(&mut off, b, f), "blend {b}");
    }
    let s = on.stats();
    assert_eq!(
        (
            s.pipe_parts,
            s.pipe_unspec_builds,
            s.pipe_unspec_failures,
            s.pipe_bases_queued
        ),
        (1, 1, 0, 1)
    );
    // the base job builds only the base: keys 3 and 4 are the specialisations
    assert_eq!(
        (s.pipe_full_builds, s.pipe_specialised, s.pipe_spec_failures),
        (2, 2, 0)
    );
    assert_eq!(s.pipelines_built, 4);
}
