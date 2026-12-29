//! Multisampled rendering through the ring: draws into 2x/4x/8x targets, the standard
//! sample pattern, SampleMask, SV_Coverage, alpha-to-coverage, per-sample shading
//! (SV_SampleIndex) and resolve. Individual samples are read back exactly by a
//! fullscreen pass whose pixel shader loads them with ld_ms (one sample per channel).
#![cfg(target_os = "macos")]
mod common;
#[path = "../../vmmate-dxbc/tests/shaders/mod.rs"]
mod shaders;

use common::*;
use shaders::probe::{RET_FLOAT, dcl_tex, dim};
use vmmate_dxbc::ShaderKind::Pixel;
use vmmate_dxbc::asm::*;
use vmmate_dxbc::opcodes::reg;
use vmmate_gpu::ExecError;
use vmmate_gpucmd::cmd::{op, *};
use vmmate_gpucmd::{Any, Cmd, Data, Ext, List};

const MS: u32 = 200;
const MS_RTV: u32 = 201;
const MS_SRV: u32 = 202;
const OUT: u32 = 203;
const OUT_RTV: u32 = 204;
const FS_VS: u32 = 205;
const READ_PS: u32 = 206;
const QUADS: u32 = 207;
const A2C: u32 = 208;
const COVERAGE_PS: u32 = 209;
const SAMPLE_PS: u32 = 210;
const RESOLVED: u32 = 211;
const NO_CULL: u32 = 212;
const OFF: u64 = 1024;

/// ps_5_0: o0 = (t0[pos, sample 0].x, sample 1 .x, sample 2 .x, sample 3 .x) of a
/// Texture2DMS t0 (ld_ms at the pixel's integer position).
fn read_samples_ps() -> Vec<u8> {
    shaders::ps(&[shaders::pos_in()], |a| {
        shaders::temps(a, 2);
        dcl_tex(a, 0, dim::TEX2DMS, RET_FLOAT);
        a.ins("ftou", &[r(0, "xy"), v(0, "xyxx")])
            .ins("mov", &[r(0, "zw"), Opnd::imm([0; 4])]);
        for (i, lane) in ["x", "y", "z", "w"].iter().enumerate() {
            a.ins(
                "ld_ms",
                &[
                    r(1, "xyzw"),
                    rs(0, "xyzw"),
                    t(0, "xyzw"),
                    Opnd::imm1(i as u32),
                ],
            )
            .ins("mov", &[o(0, lane), rs(1, "x")]);
        }
    })
}

/// ps_5_0: o0 = (1, 0, 0, 1), oMask (SV_Coverage) = `mask`.
fn coverage_ps(mask: u32) -> Vec<u8> {
    let mut a = Asm::new(Pixel, 5, 0);
    a.ins("mov", &[o(0, "xyzw"), Opnd::immf([1.0, 0.0, 0.0, 1.0])])
        .ins(
            "mov",
            &[
                Opnd::scalar(reg::OUTPUT_COVERAGE_MASK, &[]),
                Opnd::imm1(mask),
            ],
        )
        .ins("ret", &[]);
    shader(
        &[shaders::pos_in()],
        &[
            Sig::f("SV_Target", 0, 0, 0, 0xf),
            Sig("SV_Coverage", 0, 0, 1, 0xffff_ffff, 0x1),
        ],
        &a,
    )
}

/// ps_5_0 run per sample: o0 = (SV_SampleIndex * 0.25, 0, 0, 1).
fn sample_index_ps() -> Vec<u8> {
    shaders::ps(
        &[
            shaders::pos_in(),
            Sig("SV_SampleIndex", 0, sv::SAMPLE_INDEX, 1, 1, 0x1),
        ],
        |a| {
            shaders::temps(a, 1);
            a.ins("utof", &[r(0, "x"), v(1, "x")])
                .ins(
                    "mul",
                    &[o(0, "x"), rs(0, "x"), Opnd::imm1(0.25f32.to_bits())],
                )
                .ins("mov", &[o(0, "yzw"), Opnd::immf([0.0, 0.0, 0.0, 1.0])]);
        },
    )
}

/// Rectangles (POSITION float2 + COLOR float4, 6 vertices each) from x0 to x1 in NDC,
/// full height, colour (2r, g, b, a) (the canned vertex shader halves red).
fn rects(rs: &[(f32, f32, [f32; 4])]) -> Vec<u8> {
    let mut v = Vec::new();
    for &(x0, x1, [r, g, b, a]) in rs {
        // Clockwise as seen: front faces under the default rasterizer state.
        for (x, y) in [
            // two triangles, clockwise on screen (D3D's default front face)
            (x0, -1.0),
            (x1, 1.0),
            (x1, -1.0),
            (x0, -1.0),
            (x0, 1.0),
            (x1, 1.0),
        ] {
            v.extend(floats(&[x, y, 2.0 * r, g, b, a]));
        }
    }
    v
}

/// The canned scene plus a `samples`x RGBA8 target (RTV + SRV), a plain RGBA8 readout
/// target, the readout shaders, and `quads` as a vertex buffer.
fn rig(samples: u32, quads: &[u8]) -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.heap = vec![0; 1 << 16];
    let (fs, read, cov, si) = (
        shaders::fullscreen_vs(),
        read_samples_ps(),
        coverage_ps(3),
        sample_index_ps(),
    );
    let mut a2c = BlendDesc {
        alpha_to_coverage: true,
        ..Default::default()
    };
    a2c.targets[0].write_mask = 0xf;
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: MS,
            desc: Texture2DDesc {
                sample_count: samples,
                ..tex_desc(DXGI_R8G8B8A8_UNORM, SIZE, SIZE)
            },
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateView {
            id: MS_RTV,
            kind: ViewKind::RenderTarget,
            desc: ViewDesc {
                resource: MS,
                dimension: 6, // TEXTURE2DMS
                ..Default::default()
            },
        },
        Cmd::CreateView {
            id: MS_SRV,
            kind: ViewKind::ShaderResource,
            desc: ViewDesc {
                resource: MS,
                dimension: 6,
                ..Default::default()
            },
        },
        Cmd::CreateTexture2D {
            id: OUT,
            desc: tex_desc(DXGI_R8G8B8A8_UNORM, SIZE, SIZE),
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateView {
            id: OUT_RTV,
            kind: ViewKind::RenderTarget,
            desc: rtv_desc(OUT),
        },
        Cmd::CreateTexture2D {
            id: RESOLVED,
            desc: tex_desc(DXGI_R8G8B8A8_UNORM, SIZE, SIZE),
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateShader {
            id: FS_VS,
            stage: ShaderStage::Vertex,
            dxbc: Data::Inline(&fs),
        },
        Cmd::CreateShader {
            id: READ_PS,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&read),
        },
        Cmd::CreateShader {
            id: COVERAGE_PS,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&cov),
        },
        Cmd::CreateShader {
            id: SAMPLE_PS,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&si),
        },
        Cmd::CreateBuffer {
            id: QUADS,
            desc: BufferDesc {
                size: quads.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(quads),
        },
        Cmd::CreateBlendState { id: A2C, desc: a2c },
        // the catalog's fullscreen triangle is counter-clockwise (D3D culls it)
        Cmd::CreateRasterizerState {
            id: NO_CULL,
            desc: RasterizerDesc {
                fill: 3, // SOLID
                cull: 1, // NONE
                depth_clip: true,
                ..Default::default()
            },
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

/// Clears the multisampled target to black and draws `vertices` of the quads buffer
/// with `state` (canned shaders unless overridden).
fn draw_ms(rig: &mut Rig, state: PipelineState, vertices: u32) {
    draw_ms_then(rig, state, vertices, None::<Ext<'_>>);
}

/// [`draw_ms`], then `then` in the same drain.
fn draw_ms_then<'a, T: Into<Any<'a>>>(
    rig: &mut Rig,
    state: PipelineState,
    vertices: u32,
    then: impl IntoIterator<Item = T>,
) {
    let colors = [ColorAttachment {
        rtv: MS_RTV,
        load: LoadAction::Clear,
        clear: [0.0, 0.0, 0.0, 0.0],
    }];
    draw_into_then(rig, &colors, state, vertices, then);
}

/// [`draw_ms_then`] into the attachments `colors`.
fn draw_into_then<'a, T: Into<Any<'a>>>(
    rig: &mut Rig,
    colors: &[ColorAttachment],
    state: PipelineState,
    vertices: u32,
    then: impl IntoIterator<Item = T>,
) {
    let vbs = [VertexBuffer {
        buffer: QUADS,
        stride: 24,
        offset: 0,
    }];
    let zeros = floats(&[0.0; 4]);
    let mut cmds: Vec<Any<'_>> = [
        Cmd::BeginPass {
            colors: List::Slice(colors),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState { state },
        Cmd::SetViewports {
            viewports: List::Slice(&VIEWPORT),
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&vbs),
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
            bytes: &zeros,
        },
        Cmd::Draw {
            vertex_count: vertices,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        },
        Cmd::EndPass,
    ]
    .into_iter()
    .map(Any::from)
    .collect();
    for c in then {
        cmds.push(c.into());
    }
    rig.exec_cmds(&cmds);
}

/// Red of samples 0..3 of every pixel of the 4x target, row-major.
fn samples(rig: &mut Rig) -> Vec<[u8; 4]> {
    let colors = [ColorAttachment {
        rtv: OUT_RTV,
        load: LoadAction::DontCare,
        clear: [0.0; 4],
    }];
    let srvs = [MS_SRV];
    let len = u64::from(SIZE * SIZE * 4);
    let fence = rig.p.completed_fence() + 1;
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&colors),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
                vs: FS_VS,
                ps: READ_PS,
                input_layout: 0,
                rasterizer: NO_CULL,
                ..state()
            },
        },
        Cmd::SetViewports {
            viewports: List::Slice(&VIEWPORT),
        },
        Cmd::SetShaderResources {
            stage: ShaderStage::Pixel,
            start_slot: 0,
            views: List::Slice(&srvs),
        },
        Cmd::Draw {
            vertex_count: 3,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        },
        Cmd::EndPass,
    ]);
    rig.exec_cmds(&[Ext::Readback {
        resource: OUT,
        subresource: 0,
        src_box: None,
        offset: OFF,
        len,
        row_pitch: 0,
        depth_pitch: 0,
    }]);
    rig.exec_cmds(&[Cmd::Fence { value: fence }]);
    assert_eq!(rig.take_errors(), vec![]);
    let bytes = &rig.heap[OFF as usize..(OFF + len) as usize];
    bytes.as_chunks::<4>().0.to_vec()
}

fn at(px: &[[u8; 4]], x: u32, y: u32) -> [u8; 4] {
    px[(y * SIZE + x) as usize]
}

/// Resolves the multisampled target and reads it back (RGBA8, row-major).
fn resolved(rig: &mut Rig) -> Vec<[u8; 4]> {
    let len = u64::from(SIZE * SIZE * 4);
    let fence = rig.p.completed_fence() + 1;
    rig.exec_cmds(&[Ext::ResolveSubresource {
        dst: RESOLVED,
        dst_subresource: 0,
        src: MS,
        src_subresource: 0,
        format: DXGI_R8G8B8A8_UNORM,
    }]);
    rig.exec_cmds(&[Ext::Readback {
        resource: RESOLVED,
        subresource: 0,
        src_box: None,
        offset: OFF,
        len,
        row_pitch: 0,
        depth_pitch: 0,
    }]);
    rig.exec_cmds(&[Cmd::Fence { value: fence }]);
    assert_eq!(rig.take_errors(), vec![]);
    rig.heap[OFF as usize..(OFF + len) as usize]
        .as_chunks::<4>()
        .0
        .to_vec()
}

const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];

/// A 4x draw covers exactly the samples inside it, at D3D's standard 4x positions
/// (1/16 units: (6, 2), (14, 6), (2, 10), (10, 14)); the resolve averages them.
#[test]
fn four_samples_follow_the_standard_pattern_and_resolve() {
    vmmate_gpulock::gpu_test_guard!();
    // Left edge of the rectangle: x = 8.5 pixels (NDC 0.0625): pixel 8's samples 0 and 2
    // (x offsets 6/16, 2/16) are inside, 1 and 3 (14/16, 10/16) outside.
    let mut rig = rig(4, &rects(&[(-1.0, 0.0625, RED)]));
    draw_ms(&mut rig, state(), 6);
    assert_eq!(rig.take_errors(), vec![]);
    let s = samples(&mut rig);
    assert_eq!(at(&s, 7, 5), [255; 4], "inside");
    assert_eq!(
        at(&s, 8, 5),
        [255, 0, 255, 0],
        "edge pixel: samples 0 and 2"
    );
    assert_eq!(at(&s, 9, 5), [0; 4], "outside");
    let r = resolved(&mut rig);
    assert_eq!(at(&r, 7, 5), [255, 0, 0, 255]);
    assert_eq!(at(&r, 9, 5), [0, 0, 0, 0]);
    // (255 + 0 + 255 + 0) / 4 = 127.5 per channel, rounded to nearest
    assert_eq!(at(&r, 8, 5), [128, 0, 0, 128]);
    let st = rig.stats();
    assert_eq!((st.errors, st.draws), (0, 2));
}

/// SampleMask (OMSetBlendState) keeps only its samples: 0b0101 covers samples 0 and 2;
/// a mask with none of the pass's samples draws nothing; SV_Coverage from the shader is
/// ANDed with it.
#[test]
fn sample_mask_and_shader_coverage_select_samples() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig(4, &rects(&[(-1.0, 1.0, RED)]));
    let masked = |sample_mask| PipelineState {
        sample_mask,
        ..state()
    };
    draw_ms(&mut rig, masked(0b0101), 6);
    assert_eq!(at(&samples(&mut rig), 3, 3), [255, 0, 255, 0]);
    draw_ms(&mut rig, masked(0xffff_fff0), 6);
    assert_eq!(
        at(&samples(&mut rig), 3, 3),
        [0; 4],
        "no sample of the pass"
    );
    draw_ms(&mut rig, masked(u32::MAX), 6);
    assert_eq!(at(&samples(&mut rig), 3, 3), [255; 4]);
    // the shader writes SV_Coverage 0b0011
    let cov = |sample_mask| PipelineState {
        ps: COVERAGE_PS,
        sample_mask,
        ..state()
    };
    draw_ms(&mut rig, cov(u32::MAX), 6);
    assert_eq!(at(&samples(&mut rig), 3, 3), [255, 255, 0, 0]);
    draw_ms(&mut rig, cov(0b0110), 6);
    assert_eq!(at(&samples(&mut rig), 3, 3), [0, 255, 0, 0]);
    assert_eq!(rig.take_errors(), vec![]);
    let st = rig.stats();
    assert_eq!(st.draws, 4 + 5, "the empty-mask draw is skipped");

    // Single-sampled targets: bit 0 decides (D3D applies the mask to sample 0).
    let ps_cb = floats(&[0.0; 4]);
    for (sample_mask, want) in [(0b10, [255, 0, 0, 255]), (0b01, [128, 51, 51, 255])] {
        let mut cmds = frame_cmds(&ps_cb);
        cmds[1] = Cmd::SetState {
            state: PipelineState {
                sample_mask,
                ..state()
            },
        };
        rig.exec_cmds(&cmds);
        // BGRA: the blue clear, or the canned colour (0.2, 0.2, 0.5)
        assert_eq!(
            rig.frames.pop().unwrap().px(8, 8),
            want,
            "mask {sample_mask:#b}"
        );
    }
    assert_eq!(rig.take_errors(), vec![]);
}

/// Alpha-to-coverage: alpha 0 covers no sample, alpha 1 all of them, alpha 0.5 half.
#[test]
fn alpha_to_coverage_turns_alpha_into_samples() {
    vmmate_gpulock::gpu_test_guard!();
    let quads = rects(&[
        (-1.0, -0.5, [1.0, 0.0, 0.0, 0.0]),
        (-0.5, 0.0, [1.0, 0.0, 0.0, 0.5]),
        (0.0, 1.0, [1.0, 0.0, 0.0, 1.0]),
    ]);
    let mut rig = rig(4, &quads);
    draw_ms(
        &mut rig,
        PipelineState {
            blend: A2C,
            ..state()
        },
        18,
    );
    let s = samples(&mut rig);
    assert_eq!(rig.take_errors(), vec![]);
    let covered = |p: [u8; 4]| p.iter().filter(|&&c| c == 255).count();
    for y in 0..SIZE {
        assert_eq!(covered(at(&s, 1, y)), 0, "alpha 0");
        assert_eq!(
            covered(at(&s, 5, y)),
            2,
            "alpha 0.5 at (5, {y}): {:?}",
            at(&s, 5, y)
        );
        assert_eq!(covered(at(&s, 12, y)), 4, "alpha 1");
    }
}

/// SV_SampleIndex makes the pixel shader run once per sample: sample i gets i / 4.
#[test]
fn sample_index_runs_the_pixel_shader_per_sample() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig(4, &rects(&[(-1.0, 1.0, RED)]));
    draw_ms(
        &mut rig,
        PipelineState {
            ps: SAMPLE_PS,
            ..state()
        },
        6,
    );
    // 0.25 * 255 = 63.75, 0.5 * 255 = 127.5, 0.75 * 255 = 191.25, rounded to nearest
    assert_eq!(at(&samples(&mut rig), 4, 4), [0, 64, 128, 191]);
}

/// 2x and 8x targets (where the GPU supports them) draw and resolve; a pass mixing
/// sample counts is refused.
#[test]
fn other_sample_counts_draw_and_mixed_counts_are_refused() {
    vmmate_gpulock::gpu_test_guard!();
    let dev = vmmate_metal::Device::system_default().expect("Metal device");
    for n in [2, 8] {
        if !dev.supports_sample_count(n) {
            eprintln!("{n}x not supported by this GPU: skipped");
            continue;
        }
        let mut rig = rig(n, &rects(&[(-1.0, 0.0, RED)]));
        draw_ms(&mut rig, state(), 6);
        let r = resolved(&mut rig);
        assert_eq!(at(&r, 3, 3), [255, 0, 0, 255], "{n}x inside");
        assert_eq!(at(&r, 12, 3), [0; 4], "{n}x outside");
    }
    let mut rig = rig(4, &rects(&[(-1.0, 1.0, RED)]));
    let colors = [
        ColorAttachment {
            rtv: MS_RTV,
            load: LoadAction::Load,
            clear: [0.0; 4],
        },
        ColorAttachment {
            rtv: OUT_RTV,
            load: LoadAction::Load,
            clear: [0.0; 4],
        },
    ];
    rig.exec_cmds(&[Cmd::BeginPass {
        colors: List::Slice(&colors),
        depth: DepthAttachment::default(),
    }]);
    assert_eq!(
        rig.take_errors(),
        vec![ExecError::BadValue {
            op: op::BEGIN_PASS,
            what: "render targets of different sample counts"
        }]
    );
}

/// A pass that renders a multisampled target resolved right after it: once the executor
/// has seen that resolve, the pass's own encoder resolves (StoreAndMultisampleResolve)
/// instead of a resolve pass reloading the samples (`tbdr`); same pixels.
#[test]
fn resolves_after_the_pass_happen_in_the_pass() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig(4, &rects(&[(-1.0, 0.0625, RED)]));
    rig.exec.set_passopt(true);
    let resolve = Ext::ResolveSubresource {
        dst: RESOLVED,
        dst_subresource: 0,
        src: MS,
        src_subresource: 0,
        format: DXGI_R8G8B8A8_UNORM,
    };
    draw_ms_then(&mut rig, state(), 6, Some(resolve));
    let first = resolved(&mut rig);
    assert_eq!(rig.stats().inpass_resolves, 0);
    draw_ms_then(&mut rig, state(), 6, Some(resolve));
    let second = resolved(&mut rig);
    assert_eq!(rig.stats().inpass_resolves, 1);
    assert_eq!(first, second);
    assert_eq!(at(&second, 8, 5), [128, 0, 0, 128]);
    // the samples were stored too
    assert_eq!(at(&samples(&mut rig), 8, 5), [255, 0, 255, 0]);
    // a pass opened with the resolve texture but not followed by the resolve: stored only
    draw_ms(&mut rig, state(), 6);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(at(&samples(&mut rig), 8, 5), [255, 0, 255, 0]);
    assert_eq!(rig.stats().inpass_resolves, 1);
}

/// Two passes a frame attach the multisampled target (a first one with a second target,
/// then one with it alone, as Godot's Forward+ passes do) and one ResolveSubresource
/// follows: once the resolving pass is known, only it resolves into the scratch (the other
/// stores its samples only); the resolve stays in the pass and its pixels are unchanged.
#[test]
fn only_the_pass_before_the_resolve_resolves() {
    vmmate_gpulock::gpu_test_guard!();
    const MS2: u32 = 214;
    const MS2_RTV: u32 = 215;
    let mut rig = rig(4, &rects(&[(-1.0, 0.0625, RED)]));
    rig.exec.set_passopt(true);
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: MS2,
            desc: Texture2DDesc {
                sample_count: 4,
                ..tex_desc(DXGI_R8G8B8A8_UNORM, SIZE, SIZE)
            },
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateView {
            id: MS2_RTV,
            kind: ViewKind::RenderTarget,
            desc: ViewDesc {
                resource: MS2,
                dimension: 6,
                ..Default::default()
            },
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let both = [
        ColorAttachment {
            rtv: MS_RTV,
            load: LoadAction::Clear,
            clear: [0.0; 4],
        },
        ColorAttachment {
            rtv: MS2_RTV,
            load: LoadAction::Clear,
            clear: [0.0; 4],
        },
    ];
    let alone = [ColorAttachment {
        rtv: MS_RTV,
        load: LoadAction::Load,
        clear: [0.0; 4],
    }];
    let resolve = Ext::ResolveSubresource {
        dst: RESOLVED,
        dst_subresource: 0,
        src: MS,
        src_subresource: 0,
        format: DXGI_R8G8B8A8_UNORM,
    };
    let frame = |rig: &mut Rig| {
        draw_into_then(rig, &both, state(), 6, None::<Ext<'_>>);
        draw_into_then(rig, &alone, state(), 6, Some(resolve));
        assert_eq!(rig.take_errors(), vec![]);
    };
    // frame 1 remembers the resolve; frame 2 resolves in both passes, the second in the
    // pass, and learns which pass that was; frame 3 resolves only in that one
    frame(&mut rig);
    frame(&mut rig);
    let s2 = rig.stats();
    assert_eq!(s2.inpass_resolves, 1);
    assert_eq!(s2.resolve_skips, 0);
    frame(&mut rig);
    let s3 = rig.stats();
    assert_eq!(
        s3.inpass_resolves, 2,
        "the predicted pass resolved in the pass"
    );
    assert_eq!(s3.resolve_skips, 1, "the first pass did not resolve");
    let px = resolved(&mut rig);
    assert_eq!(at(&px, 8, 5), [128, 0, 0, 128]);
    assert_eq!(at(&samples(&mut rig), 8, 5), [255, 0, 255, 0]);
}

/// A discard of the resolve destination before an in-pass resolve: the resolve defines
/// the destination again, so a later pass loading it loads (not DontCare) and sees the
/// resolved pixels (`tbdr`; review gfx-tbdr HIGH).
#[test]
fn a_discard_before_an_inpass_resolve_does_not_drop_it() {
    vmmate_gpulock::gpu_test_guard!();
    const RESOLVED_RTV: u32 = 213;
    let mut rig = rig(4, &rects(&[(-1.0, 0.0625, RED)]));
    rig.exec.set_passopt(true);
    rig.exec_cmds(&[Cmd::CreateView {
        id: RESOLVED_RTV,
        kind: ViewKind::RenderTarget,
        desc: rtv_desc(RESOLVED),
    }]);
    let resolve = Ext::ResolveSubresource {
        dst: RESOLVED,
        dst_subresource: 0,
        src: MS,
        src_subresource: 0,
        format: DXGI_R8G8B8A8_UNORM,
    };
    // the first resolve is remembered; the second pass resolves in the pass
    draw_ms_then(&mut rig, state(), 6, Some(resolve));
    let before = rig.stats();
    let load = [ColorAttachment {
        rtv: RESOLVED_RTV,
        load: LoadAction::Load,
        clear: [0.0; 4],
    }];
    let len = u64::from(SIZE * SIZE * 4);
    let fence = rig.p.completed_fence() + 1;
    // in the drain of the pass (its encoder lingers): discard, resolve, load
    let then: [Any<'_>; 6] = [
        Ext::Discard { id: RESOLVED }.into(),
        resolve.into(),
        Cmd::BeginPass {
            colors: List::Slice(&load),
            depth: DepthAttachment::default(),
        }
        .into(),
        Cmd::EndPass.into(),
        Ext::Readback {
            resource: RESOLVED,
            subresource: 0,
            src_box: None,
            offset: OFF,
            len,
            row_pitch: 0,
            depth_pitch: 0,
        }
        .into(),
        Cmd::Fence { value: fence }.into(),
    ];
    draw_ms_then(&mut rig, state(), 6, then);
    assert_eq!(rig.take_errors(), vec![]);
    let s = rig.stats();
    assert_eq!(s.inpass_resolves - before.inpass_resolves, 1);
    assert_eq!(
        s.load_skips, before.load_skips,
        "the resolved texture loads DontCare"
    );
    let px = rig.heap[OFF as usize..(OFF + len) as usize]
        .as_chunks::<4>()
        .0
        .to_vec();
    assert_eq!(at(&px, 8, 5), [128, 0, 0, 128]);
}

/// `Ext::ResolveHint` (1.17): the hinted pass resolves straight into the ResolveSubresource's
/// destination as it ends (no scratch texture, no copy), from the first frame; a hint whose
/// destination differs from the resolve that follows, or one voided by a resolve before its
/// pass, changes no pixel.
#[test]
fn a_hinted_pass_resolves_straight_into_the_target() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig(4, &rects(&[(-1.0, 0.0625, RED)]));
    rig.exec.set_passopt(true);
    let resolve = Ext::ResolveSubresource {
        dst: RESOLVED,
        dst_subresource: 0,
        src: MS,
        src_subresource: 0,
        format: DXGI_R8G8B8A8_UNORM,
    };
    let hint = |dst| Ext::ResolveHint {
        src: MS,
        dst,
        dst_subresource: 0,
    };
    let len = u64::from(SIZE * SIZE * 4);
    let read = |rig: &mut Rig| -> Vec<[u8; 4]> {
        let fence = rig.p.completed_fence() + 1;
        rig.exec_cmds(&[Ext::Readback {
            resource: RESOLVED,
            subresource: 0,
            src_box: None,
            offset: OFF,
            len,
            row_pitch: 0,
            depth_pitch: 0,
        }]);
        rig.exec_cmds(&[Cmd::Fence { value: fence }]);
        assert_eq!(rig.take_errors(), vec![]);
        rig.heap[OFF as usize..(OFF + len) as usize]
            .as_chunks::<4>()
            .0
            .to_vec()
    };
    // first frame, hinted: resolved by the pass itself
    rig.exec_cmds(&[hint(RESOLVED)]);
    draw_ms_then(&mut rig, state(), 6, Some(resolve));
    let px = read(&mut rig);
    let s = rig.stats();
    assert_eq!((s.inpass_resolves, s.hinted_resolves), (1, 1));
    assert_eq!(at(&px, 8, 5), [128, 0, 0, 128]);
    // inside the rectangle (x0 = -1 to x1 = 0.0625: pixels 0..8.5) and outside it
    assert_eq!(at(&px, 2, 5), [255, 0, 0, 255]);
    assert_eq!(at(&px, 12, 5), [0, 0, 0, 0]);
    // the samples were stored too
    assert_eq!(at(&samples(&mut rig), 8, 5), [255, 0, 255, 0]);
    // a hint naming another texture (OUT) than the resolve that follows: not hinted, same
    // pixels
    rig.exec_cmds(&[hint(OUT)]);
    draw_ms_then(&mut rig, state(), 6, Some(resolve));
    let px2 = read(&mut rig);
    assert_eq!(rig.stats().hinted_resolves, 1);
    assert_eq!(px2, px);
    // a hint voided by a resolve before its pass: the next pass is not hinted
    rig.exec_cmds(&[hint(RESOLVED).into(), Any::from(resolve)]);
    draw_ms_then(&mut rig, state(), 6, Some(resolve));
    assert_eq!(read(&mut rig), px);
    assert_eq!(rig.stats().hinted_resolves, 1);
}

/// A hinted resolve is given up when the resolve's destination is a pixel-shader UAV of
/// the pass (bound before the pass or inside it): Metal resolves tile by tile, so the
/// pass's draws could read or write texels already resolved. Same pixels, no hint taken.
#[test]
fn a_pixel_uav_of_the_destination_drops_the_hint() {
    vmmate_gpulock::gpu_test_guard!();
    const DST: u32 = 213;
    const DST_UAV: u32 = 214;
    let mut rig = rig(4, &rects(&[(-1.0, 0.0625, RED)]));
    rig.exec.set_passopt(true);
    let mut desc = tex_desc(DXGI_R8G8B8A8_UNORM, SIZE, SIZE);
    desc.bind_flags |= 0x80; // UNORDERED_ACCESS
    rig.exec_cmds(&[
        Any::from(Cmd::CreateTexture2D {
            id: DST,
            desc,
            row_pitch: 0,
            init: Data::None,
        }),
        Any::from(Ext::CreateUnorderedAccessView {
            id: DST_UAV,
            desc: UavDesc {
                resource: DST,
                format: 0,
                dimension: 4, // TEXTURE2D
                mip: 0,
                first: 0,
                count: 1,
                flags: 0,
            },
        }),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let resolve = Ext::ResolveSubresource {
        dst: DST,
        dst_subresource: 0,
        src: MS,
        src_subresource: 0,
        format: DXGI_R8G8B8A8_UNORM,
    };
    let hint = Ext::ResolveHint {
        src: MS,
        dst: DST,
        dst_subresource: 0,
    };
    static BIND: [u32; 1] = [214];
    static UNBIND: [u32; 1] = [0];
    let uav = |views: &'static [u32]| Ext::SetUnorderedAccessViews {
        stage: ShaderStage::Pixel,
        start_slot: 1,
        views: List::Slice(views),
        counts: List::Slice(&[]),
    };
    // bound before the pass: the pass does not take the hint (the scratch path resolves)
    rig.exec_cmds(&[Any::from(uav(&BIND)), Any::from(hint)]);
    draw_ms_then(&mut rig, state(), 6, Some(resolve));
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.stats().hinted_resolves, 0);
    // bound inside the hinted pass (after its draw): given up as well
    rig.exec_cmds(&[Any::from(uav(&UNBIND)), Any::from(hint)]);
    draw_ms_then(
        &mut rig,
        state(),
        6,
        [Any::from(uav(&BIND)), Any::from(resolve)],
    );
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.stats().hinted_resolves, 0);
    // unbound: hinted again
    rig.exec_cmds(&[Any::from(uav(&UNBIND)), Any::from(hint)]);
    draw_ms_then(&mut rig, state(), 6, Some(resolve));
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.stats().hinted_resolves, 1);
}

/// One frame of a transient multisampled target (`tbdr`, VMMATE_TBDR_SPEC=1): cleared and
/// drawn, resolved by its pass (in-pass resolve), never read otherwise; the resolve read
/// back, then a Present ends the frame. Returns the resolved pixels.
fn transient_frame(rig: &mut Rig) -> Vec<[u8; 4]> {
    let len = u64::from(SIZE * SIZE * 4);
    let fence = rig.p.completed_fence() + 1;
    let resolve = Ext::ResolveSubresource {
        dst: RESOLVED,
        dst_subresource: 0,
        src: MS,
        src_subresource: 0,
        format: DXGI_R8G8B8A8_UNORM,
    };
    draw_ms_then(rig, state(), 6, Some(resolve));
    rig.exec_cmds(&[Ext::Readback {
        resource: RESOLVED,
        subresource: 0,
        src_box: None,
        offset: OFF,
        len,
        row_pitch: 0,
        depth_pitch: 0,
    }]);
    rig.exec_cmds(&[Cmd::Fence { value: fence }]);
    rig.exec_cmds(&[Cmd::Present {
        texture: RT,
        hwnd: HWND,
        sync_interval: 0,
        flags: 0,
    }]);
    assert_eq!(rig.take_errors(), vec![]);
    rig.frames.clear();
    rig.heap[OFF as usize..(OFF + len) as usize]
        .as_chunks::<4>()
        .0
        .to_vec()
}

/// A multisampled target that every frame clears and only its own pass resolves becomes
/// transient: its passes attach a memoryless stand-in (nothing stored, its own storage
/// purgeable) and resolve the same pixels as with speculation off. Reading its samples
/// afterwards is a miss that makes it resident and stored again.
#[test]
fn transient_multisampled_targets_go_memoryless() {
    vmmate_gpulock::gpu_test_guard!();
    let quads = rects(&[(-1.0, 0.0625, RED)]);
    let run = |mode: vmmate_gpucmd::tbdrspec::Mode| {
        let mut rig = rig(4, &quads);
        rig.exec.set_passopt(true);
        rig.exec.set_tbdr_spec(mode);
        let frames: Vec<_> = (0..8).map(|_| transient_frame(&mut rig)).collect();
        (frames, rig)
    };
    let (on, mut rig) = run(vmmate_gpucmd::tbdrspec::Mode::On);
    let (off, _) = run(vmmate_gpucmd::tbdrspec::Mode::Off);
    assert_eq!(on, off);
    assert_eq!(at(&on[7], 8, 5), [128, 0, 0, 128]);
    let s = rig.exec.tbdr_spec_stats();
    assert!(s.memoryless >= 2, "{s:?}");
    assert_eq!((s.misses, s.transients), (0, 1), "{s:?}");
    // the samples are read: a miss, then the target is stored again
    let _ = samples(&mut rig);
    assert_eq!(rig.exec.tbdr_spec_stats().misses, 1);
    transient_frame(&mut rig);
    draw_ms(&mut rig, state(), 6);
    assert_eq!(at(&samples(&mut rig), 8, 5), [255, 0, 255, 0]);
    assert_eq!(rig.take_errors(), vec![]);
}

#[test]
fn transient_multisampled_targets_pass_metal_validation() {
    vmmate_gpulock::gpu_test_guard!();
    passes_metal_validation(&["transient_multisampled_targets_go_memoryless"]);
}
