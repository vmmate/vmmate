//! GPU integration tests for G-COVER coverage-proven `Load -> DontCare`
//! (`VMMATE_TBDR_COVER=log|1`, default off).
//!
//! Compile-checked locally via `--no-run`; executed on Metal hardware via the GPU test queue.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_dxbc::ShaderKind;
use vmmate_dxbc::asm::{Asm, Opnd, Sig, cb, o, r, rs, shader, sv, v};
use vmmate_dxbc::opcodes::reg;
use vmmate_gpu::{CoverMode, CoverReject};
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Any, Cmd, Data, Ext, List};
use vmmate_metal::{StorageMode, TextureUsage};

const DXGI_D32_FLOAT: u32 = 40;
const BIND_RTV: u32 = 0x20;
const BIND_DSV: u32 = 0x40;
const BIND_SRV: u32 = 0x08;

// Distinct test object IDs above `common`'s canned scene IDs.
const VS_VID: u32 = 100;
const VS_QUAD_CB: u32 = 101;
const PS_SOLID: u32 = 102;
const PS_DISCARD_LEFT: u32 = 103;
const VB_QUAD: u32 = 104;
const LAYOUT_POS2: u32 = 105;
const RS_SCISSOR: u32 = 106;
const BS_ALPHA_BLEND: u32 = 107;
const DSS_DEPTH_LESS: u32 = 108;
const DS_TEX: u32 = 109;
const DSV: u32 = 110;
const RT2: u32 = 111;
const RTV2: u32 = 112;
const RT_COPY: u32 = 113;

const PRESENT_RT: Cmd<'static> = Cmd::Present {
    texture: RT,
    hwnd: HWND,
    sync_interval: 0,
    flags: 0,
};

const PRESENT_COPY: Cmd<'static> = Cmd::Present {
    texture: RT_COPY,
    hwnd: HWND,
    sync_interval: 0,
    flags: 0,
};

static LOAD_RT: [ColorAttachment; 1] = [ColorAttachment {
    rtv: RTV,
    load: LoadAction::Load,
    clear: [0.0; 4],
}];

static CLEAR_SENTINEL: [ColorAttachment; 1] = [ColorAttachment {
    rtv: RTV,
    load: LoadAction::Clear,
    clear: [0.25, 0.5, 0.75, 1.0],
}];

static FULL_VP: [Viewport; 1] = [Viewport {
    x: 0.0,
    y: 0.0,
    width: SIZE as f32,
    height: SIZE as f32,
    min_depth: 0.0,
    max_depth: 1.0,
}];

static HALF_VP: [Viewport; 1] = [Viewport {
    x: 0.0,
    y: 0.0,
    width: (SIZE / 2) as f32,
    height: SIZE as f32,
    min_depth: 0.0,
    max_depth: 1.0,
}];

static HALF_SCISSOR: [Rect; 1] = [Rect {
    left: 0,
    top: 0,
    right: (SIZE / 2) as i32,
    bottom: SIZE as i32,
}];

static ELEMENTS_POS2: [InputElement<'static>; 1] = [InputElement {
    semantic: b"POSITION",
    semantic_index: 0,
    format: DXGI_R32G32_FLOAT,
    input_slot: 0,
    aligned_byte_offset: 0,
    per_instance: false,
    instance_step_rate: 0,
}];

static VBS_QUAD: [VertexBuffer; 1] = [VertexBuffer {
    buffer: VB_QUAD,
    stride: 8,
    offset: 0,
}];

fn dcl_temps(a: &mut Asm, n: u32) {
    a.full("dcl_temps", 0, &[], &[], &[n]);
}

fn dcl_cb(a: &mut Asm, slot: u32, size: u32) {
    a.ins(
        "dcl_constant_buffer",
        &[Opnd::src(reg::CONSTANT_BUFFER, &[slot, size], "xyzw")],
    );
}

/// vs_5_0: classic 3-vertex `SV_VertexID` fullscreen triangle (CW in Y-down screen space).
fn vs_sv_vertexid_fullscreen() -> Vec<u8> {
    let mut a = Asm::new(ShaderKind::Vertex, 5, 0);
    dcl_temps(&mut a, 1);
    a.ins("ishl", &[r(0, "x"), v(0, "x"), Opnd::imm([1, 0, 0, 0])])
        .ins("and", &[r(0, "x"), rs(0, "x"), Opnd::imm([2, 0, 0, 0])])
        .ins("and", &[r(0, "y"), v(0, "x"), Opnd::imm([2, 2, 0, 0])])
        .ins("utof", &[r(0, "xy"), rs(0, "xyzw")])
        .ins(
            "mad",
            &[
                o(0, "xy"),
                rs(0, "xyzw"),
                Opnd::immf([2.0, -2.0, 0.0, 0.0]),
                Opnd::immf([-1.0, 1.0, 0.0, 0.0]),
            ],
        )
        .ins("mov", &[o(0, "zw"), Opnd::immf([0.0, 0.0, 0.5, 1.0])])
        .ins("ret", &[]);
    shader(
        &[Sig("SV_VertexID", 0, sv::VERTEX_ID, 1, 0, 1)],
        &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
        &a,
    )
}

/// vs_5_0: `o0.xy = v0.xy * cb0[0].xy + cb0[0].zw; o0.zw = (0.5, 1.0)`.
fn vs_quad_with_cb() -> Vec<u8> {
    let mut a = Asm::new(ShaderKind::Vertex, 5, 0);
    dcl_cb(&mut a, 0, 1);
    a.ins(
        "mad",
        &[o(0, "xy"), v(0, "xyxy"), cb(0, 0, "xyxy"), cb(0, 0, "zwzw")],
    )
    .ins("mov", &[o(0, "zw"), Opnd::immf([0.0, 0.0, 0.5, 1.0])])
    .ins("ret", &[]);
    shader(
        &[Sig::f("POSITION", 0, 0, 0, 0x3)],
        &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
        &a,
    )
}

/// ps_5_0: unconditional solid colour from `cb0[0]`.
fn ps_solid_cb() -> Vec<u8> {
    let mut a = Asm::new(ShaderKind::Pixel, 5, 0);
    dcl_cb(&mut a, 0, 1);
    a.ins("mov", &[o(0, "xyzw"), cb(0, 0, "xyzw")])
        .ins("ret", &[]);
    shader(
        &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
        &[Sig::f("SV_Target", 0, sv::TARGET, 0, 0xf)],
        &a,
    )
}

/// ps_5_0: discards left half (`v0.x < SIZE/2`), writes `cb0[0]` on right half.
fn ps_discard_left_half() -> Vec<u8> {
    let mut a = Asm::new(ShaderKind::Pixel, 5, 0);
    dcl_temps(&mut a, 1);
    dcl_cb(&mut a, 0, 1);
    a.ins(
        "lt",
        &[r(0, "x"), v(0, "xxxx"), Opnd::immf([(SIZE / 2) as f32; 4])],
    )
    .insc("discard", 1 << 7, &[Opnd::sel1(reg::TEMP, &[0], "x")])
    .ins("mov", &[o(0, "xyzw"), cb(0, 0, "xyzw")])
    .ins("ret", &[]);
    shader(
        &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
        &[Sig::f("SV_Target", 0, sv::TARGET, 0, 0xf)],
        &a,
    )
}

/// ps_5_0: spatially-varying per-pixel RGBA pattern from `SV_Position` (`v0.xy`) so every
/// tile of the `SIZE x SIZE` target has distinct non-uniform contents (never a clear colour).
fn ps_nonuniform_pattern() -> Vec<u8> {
    let mut a = Asm::new(ShaderKind::Pixel, 5, 0);
    dcl_temps(&mut a, 1);
    // r0.x = v0.x / SIZE, r0.y = v0.y / SIZE
    a.ins(
        "mul",
        &[
            r(0, "xy"),
            v(0, "xyzw"),
            Opnd::immf([1.0 / (SIZE as f32), 1.0 / (SIZE as f32), 0.0, 0.0]),
        ],
    )
    // r0.z = frac(r0.x * 3.0 + r0.y * 5.0)
    .ins(
        "mul",
        &[r(0, "zw"), rs(0, "xxyy"), Opnd::immf([0.0, 0.0, 3.0, 5.0])],
    )
    .ins("add", &[r(0, "z"), rs(0, "zzzz"), rs(0, "wwww")])
    .ins("frc", &[r(0, "z"), rs(0, "zzzz")])
    .ins("mov", &[o(0, "xyz"), rs(0, "xyzz")])
    .ins("mov", &[o(0, "w"), Opnd::immf([1.0; 4])])
    .ins("ret", &[]);
    shader(
        &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
        &[Sig::f("SV_Target", 0, sv::TARGET, 0, 0xf)],
        &a,
    )
}

fn make_cover_rig(mode: CoverMode) -> Rig {
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    // Keep passopt on (G-COVER requires TBDR mode on); disable pass merge so Load::Load
    // passes open fresh encoders where G-COVER applies cleanly.
    rig.exec.set_pass_churn(false, false, false);
    rig.exec.set_passopt(true);
    rig.exec.set_tbdr_cover(mode);

    let vs_vid = vs_sv_vertexid_fullscreen();
    let vs_quad = vs_quad_with_cb();
    let ps_solid = ps_solid_cb();
    let ps_disc = ps_discard_left_half();
    // 4-vertex unit [0, 1]^2 strip quad (transformed by cb0=(2,-2,-1,1) to [-1,1]^2 CW).
    let quad_verts = floats(&[0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0]);

    let rs_scissor = RasterizerDesc {
        fill: 3, // SOLID
        cull: 3, // BACK
        front_ccw: false,
        depth_bias: 0,
        depth_bias_clamp: 0.0,
        slope_scaled_depth_bias: 0.0,
        depth_clip: true,
        scissor: true,
        multisample: false,
        antialiased_line: false,
    };

    let mut blend_targets = [RtBlend {
        enable: false,
        src: 2,
        dst: 1,
        op: 1,
        src_alpha: 2,
        dst_alpha: 1,
        op_alpha: 1,
        write_mask: 0x0f,
    }; 8];
    blend_targets[0] = RtBlend {
        enable: true,
        src: 5,       // SRC_ALPHA
        dst: 6,       // INV_SRC_ALPHA
        op: 1,        // ADD
        src_alpha: 2, // ONE
        dst_alpha: 1, // ZERO
        op_alpha: 1,  // ADD
        write_mask: 0x0f,
    };
    let bs_alpha = BlendDesc {
        alpha_to_coverage: false,
        independent_blend: false,
        targets: blend_targets,
    };

    let keep_stencil = StencilFace {
        fail: 1,
        depth_fail: 1,
        pass: 1,
        func: 8, // ALWAYS
    };
    let dss_less = DepthStencilDesc {
        depth_enable: true,
        depth_write: false,
        depth_func: 2, // LESS
        stencil_enable: false,
        stencil_read_mask: 0xff,
        stencil_write_mask: 0xff,
        front: keep_stencil,
        back: keep_stencil,
    };

    let ds_desc = Texture2DDesc {
        mip_levels: 1,
        bind_flags: BIND_DSV,
        ..tex_desc(DXGI_D32_FLOAT, SIZE, SIZE)
    };
    let rt_desc = Texture2DDesc {
        mip_levels: 1,
        bind_flags: BIND_RTV | BIND_SRV,
        ..tex_desc(DXGI_B8G8R8A8_UNORM, SIZE, SIZE)
    };

    rig.exec_cmds::<Any<'_>>(&[
        Cmd::CreateShader {
            id: VS_VID,
            stage: ShaderStage::Vertex,
            dxbc: Data::Inline(&vs_vid),
        }
        .into(),
        Cmd::CreateShader {
            id: VS_QUAD_CB,
            stage: ShaderStage::Vertex,
            dxbc: Data::Inline(&vs_quad),
        }
        .into(),
        Cmd::CreateShader {
            id: PS_SOLID,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps_solid),
        }
        .into(),
        Cmd::CreateShader {
            id: PS_DISCARD_LEFT,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps_disc),
        }
        .into(),
        Cmd::CreateBuffer {
            id: VB_QUAD,
            desc: BufferDesc {
                size: quad_verts.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&quad_verts),
        }
        .into(),
        Cmd::CreateInputLayout {
            id: LAYOUT_POS2,
            elements: List::Slice(&ELEMENTS_POS2),
            signature: Data::Inline(&vs_quad),
        }
        .into(),
        Cmd::CreateRasterizerState {
            id: RS_SCISSOR,
            desc: rs_scissor,
        }
        .into(),
        Cmd::CreateBlendState {
            id: BS_ALPHA_BLEND,
            desc: bs_alpha,
        }
        .into(),
        Cmd::CreateDepthStencilState {
            id: DSS_DEPTH_LESS,
            desc: dss_less,
        }
        .into(),
        Cmd::CreateTexture2D {
            id: DS_TEX,
            desc: ds_desc,
            row_pitch: 0,
            init: Data::None,
        }
        .into(),
        Cmd::CreateView {
            id: DSV,
            kind: ViewKind::DepthStencil,
            desc: ViewDesc {
                resource: DS_TEX,
                format: DXGI_D32_FLOAT,
                dimension: 3, // TEXTURE2D DSV
                mip: 0,
                mip_levels: 1,
                ..Default::default()
            },
        }
        .into(),
        Cmd::CreateTexture2D {
            id: RT2,
            desc: rt_desc,
            row_pitch: 0,
            init: Data::None,
        }
        .into(),
        Cmd::CreateView {
            id: RTV2,
            kind: ViewKind::RenderTarget,
            desc: rtv_desc(RT2),
        }
        .into(),
        Cmd::CreateTexture2D {
            id: RT_COPY,
            desc: rt_desc,
            row_pitch: 0,
            init: Data::None,
        }
        .into(),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

#[test]
fn proved_fullscreen_sv_vertexid_and_vb_strip_drop_load_with_identical_pixels() {
    vmmate_gpulock::gpu_test_guard!();

    let run_vid = |mode: CoverMode| {
        let mut rig = make_cover_rig(mode);
        let green = floats(&[0.0, 1.0, 0.0, 1.0]);
        rig.exec_cmds::<Any<'_>>(&[
            // Seed RT with sentinel colour in pass 1.
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_SENTINEL),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::EndPass.into(),
            // Pass 2 loads RT and overwrites every pixel with an SV_VertexID fullscreen tri.
            Cmd::BeginPass {
                colors: List::Slice(&LOAD_RT),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::SetState {
                state: PipelineState {
                    vs: VS_VID,
                    ps: PS_SOLID,
                    input_layout: 0,
                    topology: 4, // TRIANGLELIST
                    sample_mask: u32::MAX,
                    ..Default::default()
                },
            }
            .into(),
            Cmd::SetViewports {
                viewports: List::Slice(&FULL_VP),
            }
            .into(),
            Cmd::SetConstantBytes {
                stage: ShaderStage::Pixel,
                slot: 0,
                bytes: &green,
            }
            .into(),
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            }
            .into(),
            Cmd::EndPass.into(),
            PRESENT_RT.into(),
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let frame = rig.frames.pop().expect("presented frame");
        (rig.exec.tbdr_cover_stats(), frame)
    };

    let (off_s, off_f) = run_vid(CoverMode::Off);
    let (log_s, log_f) = run_vid(CoverMode::Log);
    let (on_s, on_f) = run_vid(CoverMode::On);

    assert_eq!(off_s.candidates, 0);
    assert_eq!(log_s.proved_loads, 1);
    assert_eq!(log_s.proved_static, 1);
    assert_eq!(on_s.proved_loads, 1);
    assert_eq!(on_s.proved_static, 1);
    assert_eq!(on_f.pixels, off_f.pixels);
    assert_eq!(log_f.pixels, off_f.pixels);
    // Green in BGRA8 = [0, 255, 0, 255] across every pixel.
    assert_eq!(on_f.px(0, 0), [0, 255, 0, 255]);
    assert_eq!(on_f.px(SIZE - 1, SIZE - 1), [0, 255, 0, 255]);

    // Also prove 4-vertex TriangleStrip quad from Float2 VB + CB transform (`Eval` path).
    let run_quad = |mode: CoverMode| {
        let mut rig = make_cover_rig(mode);
        let xform = floats(&[2.0, -2.0, -1.0, 1.0]);
        let red = floats(&[1.0, 0.0, 0.0, 1.0]);
        rig.exec_cmds::<Any<'_>>(&[
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_SENTINEL),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::EndPass.into(),
            Cmd::BeginPass {
                colors: List::Slice(&LOAD_RT),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::SetState {
                state: PipelineState {
                    vs: VS_QUAD_CB,
                    ps: PS_SOLID,
                    input_layout: LAYOUT_POS2,
                    topology: 5, // TRIANGLESTRIP
                    sample_mask: u32::MAX,
                    ..Default::default()
                },
            }
            .into(),
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&VBS_QUAD),
            }
            .into(),
            Cmd::SetConstantBytes {
                stage: ShaderStage::Vertex,
                slot: 0,
                bytes: &xform,
            }
            .into(),
            Cmd::SetConstantBytes {
                stage: ShaderStage::Pixel,
                slot: 0,
                bytes: &red,
            }
            .into(),
            Cmd::Draw {
                vertex_count: 4,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            }
            .into(),
            Cmd::EndPass.into(),
            PRESENT_RT.into(),
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let frame = rig.frames.pop().expect("presented frame");
        (rig.exec.tbdr_cover_stats(), frame)
    };

    let (_, q_off) = run_quad(CoverMode::Off);
    let (q_on_s, q_on) = run_quad(CoverMode::On);
    assert_eq!(q_on_s.proved_loads, 1);
    assert_eq!(q_on_s.proved_eval, 1);
    assert_eq!(q_on.pixels, q_off.pixels);
    assert_eq!(q_on.px(0, 0), [0, 0, 255, 255]);
}

#[test]
fn not_provable_draws_keep_load_and_preserve_sentinel_pixels() {
    vmmate_gpulock::gpu_test_guard!();

    #[derive(Clone, Copy)]
    enum Case {
        PartialViewport,
        PartialScissor,
        DiscardPs,
        DepthTestLess,
        AlphaBlendDst,
    }

    let run = |case: Case, mode: CoverMode| {
        let mut rig = make_cover_rig(mode);
        let draw_color = floats(&[1.0, 0.0, 0.0, 0.5]);
        let depth_clear = DepthAttachment {
            dsv: DSV,
            depth_load: LoadAction::Clear as u32,
            stencil_load: LoadAction::DontCare as u32,
            clear_depth: 0.2, // < drawn z=0.5 so DepthFunc::Less rejects all pixels
            clear_stencil: 0,
        };
        let pass2_depth = match case {
            Case::DepthTestLess => depth_clear,
            _ => DepthAttachment::default(),
        };
        let ps = match case {
            Case::DiscardPs => PS_DISCARD_LEFT,
            _ => PS_SOLID,
        };
        let rasterizer = match case {
            Case::PartialScissor => RS_SCISSOR,
            _ => 0,
        };
        let blend = match case {
            Case::AlphaBlendDst => BS_ALPHA_BLEND,
            _ => 0,
        };
        let depth_stencil = match case {
            Case::DepthTestLess => DSS_DEPTH_LESS,
            _ => 0,
        };
        let vp: &[Viewport] = match case {
            Case::PartialViewport => &HALF_VP,
            _ => &FULL_VP,
        };

        let mut cmds: Vec<Any<'_>> = vec![
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_SENTINEL),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::EndPass.into(),
            Cmd::BeginPass {
                colors: List::Slice(&LOAD_RT),
                depth: pass2_depth,
            }
            .into(),
            Cmd::SetState {
                state: PipelineState {
                    vs: VS_VID,
                    ps,
                    input_layout: 0,
                    blend,
                    rasterizer,
                    depth_stencil,
                    topology: 4,
                    sample_mask: u32::MAX,
                    ..Default::default()
                },
            }
            .into(),
            Cmd::SetViewports {
                viewports: List::Slice(vp),
            }
            .into(),
        ];
        if matches!(case, Case::PartialScissor) {
            cmds.push(
                Cmd::SetScissors {
                    rects: List::Slice(&HALF_SCISSOR),
                }
                .into(),
            );
        }
        cmds.extend([
            Any::from(Cmd::SetConstantBytes {
                stage: ShaderStage::Pixel,
                slot: 0,
                bytes: &draw_color,
            }),
            Any::from(Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            }),
            Any::from(Cmd::EndPass),
            Any::from(PRESENT_RT),
        ]);

        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![]);
        let frame = rig.frames.pop().expect("presented frame");
        (rig.exec.tbdr_cover_stats(), frame)
    };

    let cases = [
        (Case::PartialViewport, CoverReject::ScissorOrViewport),
        (Case::PartialScissor, CoverReject::ScissorOrViewport),
        (Case::DiscardPs, CoverReject::PsDiscardOrCov),
        (Case::DepthTestLess, CoverReject::DepthStencil),
        (Case::AlphaBlendDst, CoverReject::Blend),
    ];
    for (case, want_rej) in cases {
        let (_, off_f) = run(case, CoverMode::Off);
        let (on_s, on_f) = run(case, CoverMode::On);
        assert_eq!(on_s.proved_loads, 0, "unprovable case must keep Load");
        assert_eq!(
            on_s.rejected[want_rej as usize], 1,
            "expected reject reason {want_rej:?}, got {on_s:?}"
        );
        assert_eq!(
            on_f.pixels, off_f.pixels,
            "preserved pixels must match CoverMode::Off byte-for-byte"
        );
    }
}

#[test]
fn deferred_open_pass_with_no_draws_behaves_identically() {
    vmmate_gpulock::gpu_test_guard!();

    static CLEAR_RT_AND_LOAD_RT2: [ColorAttachment; 2] = [
        ColorAttachment {
            rtv: RTV,
            load: LoadAction::Clear,
            clear: [1.0, 0.0, 0.0, 1.0],
        },
        ColorAttachment {
            rtv: RTV2,
            load: LoadAction::Load,
            clear: [0.0; 4],
        },
    ];
    static CLEAR_RT_GREEN_AND_LOAD_RT2: [ColorAttachment; 2] = [
        ColorAttachment {
            rtv: RTV,
            load: LoadAction::Clear,
            clear: [0.0, 1.0, 0.0, 1.0],
        },
        ColorAttachment {
            rtv: RTV2,
            load: LoadAction::Load,
            clear: [0.0; 4],
        },
    ];

    // Case A: deferred pass with Clear(red) + Load(RT2) and 0 draws -> EndPass flushes clear.
    let run_zero_draw_clear = |mode: CoverMode| {
        let mut rig = make_cover_rig(mode);
        rig.exec_cmds::<Any<'_>>(&[
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_SENTINEL),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::EndPass.into(),
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_RT_AND_LOAD_RT2),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::EndPass.into(),
            PRESENT_RT.into(),
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        rig.frames.pop().expect("presented frame")
    };
    let a_off = run_zero_draw_clear(CoverMode::Off);
    let a_on = run_zero_draw_clear(CoverMode::On);
    assert_eq!(a_on.pixels, a_off.pixels);
    assert_eq!(a_on.px(0, 0), [0, 0, 255, 255]); // Red in BGRA8

    // Case B: deferred pass with Load-only and 0 draws -> preserves sentinel pixels cleanly.
    let run_zero_draw_load = |mode: CoverMode| {
        let mut rig = make_cover_rig(mode);
        rig.exec_cmds::<Any<'_>>(&[
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_SENTINEL),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::EndPass.into(),
            Cmd::BeginPass {
                colors: List::Slice(&LOAD_RT),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::EndPass.into(),
            PRESENT_RT.into(),
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        rig.frames.pop().expect("presented frame")
    };
    let b_off = run_zero_draw_load(CoverMode::Off);
    let b_on = run_zero_draw_load(CoverMode::On);
    assert_eq!(b_on.pixels, b_off.pixels);

    // Case C: deferred pass with Clear(green) + Load(RT2) interrupted by CopyResource before
    // any draw -> deferred clear flushes before CopyResource, copy sees green!
    let run_pre_draw_copy = |mode: CoverMode| {
        let mut rig = make_cover_rig(mode);
        rig.exec_cmds::<Any<'_>>(&[
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_SENTINEL),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::EndPass.into(),
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_RT_GREEN_AND_LOAD_RT2),
                depth: DepthAttachment::default(),
            }
            .into(),
            Ext::CopyResource {
                dst: RT_COPY,
                src: RT,
            }
            .into(),
            Cmd::EndPass.into(),
            PRESENT_COPY.into(),
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        rig.frames.pop().expect("presented frame")
    };
    let c_off = run_pre_draw_copy(CoverMode::Off);
    let c_on = run_pre_draw_copy(CoverMode::On);
    assert_eq!(c_on.pixels, c_off.pixels);
    assert_eq!(c_on.px(0, 0), [0, 255, 0, 255]); // Green in BGRA8
}

/// Shared helper for 880 M1 / 880 row 915 L1 / 880 row 921 N2:
/// - `placed_private = true`: allocates `RT_TARGET` as a heap-placed `StorageMode::Private`
///   render target without `PIXEL_FORMAT_VIEW` (Apple Silicon lossless compression enabled).
/// - `placed_private = false`: allocates `RT_TARGET` as the default non-placed render target
///   (`StorageMode::Shared` without `PIXEL_FORMAT_VIEW`; `exec.rs:3181-3195`).
///
/// Renders a spatially-varying non-uniform pattern in Pass 1, then runs Pass 2 with a proved
/// full-screen first draw whose `prepare()` is forced to fail after `open_pass_cover()`,
/// verifying byte-for-byte readback identity vs `CoverMode::Off` both immediately after Pass 2
/// (0-draw rollback) and after a follow-up partial draw in the same pass.
fn check_prepare_failure_rollback(placed_private: bool) {
    const HEAP_PRIV: u32 = 120;
    const RT_TARGET: u32 = 121;
    const RTV_TARGET: u32 = 122;
    const PS_PATTERN: u32 = 123;
    const READBACK_OFF: u64 = 4096;

    static CLEAR_TARGET_BLACK: [ColorAttachment; 1] = [ColorAttachment {
        rtv: RTV_TARGET,
        load: LoadAction::Clear,
        clear: [0.0, 0.0, 0.0, 1.0],
    }];
    static LOAD_TARGET_AND_CLEAR_RT2: [ColorAttachment; 2] = [
        ColorAttachment {
            rtv: RTV_TARGET,
            load: LoadAction::Load,
            clear: [0.0; 4],
        },
        ColorAttachment {
            rtv: RTV2,
            load: LoadAction::Clear,
            clear: [0.0, 0.75, 0.25, 1.0],
        },
    ];

    let ps_pattern = ps_nonuniform_pattern();
    let rt_bytes = u64::from(SIZE * SIZE * 4);
    let expected_storage = if placed_private {
        StorageMode::Private
    } else {
        StorageMode::Shared
    };

    let readback_tex = |rig: &mut Rig, resource: u32| -> Vec<u8> {
        let fence = rig.p.completed_fence() + 1;
        rig.exec_cmds::<Any<'_>>(&[
            Ext::Readback {
                resource,
                subresource: 0,
                src_box: None,
                offset: READBACK_OFF,
                len: rt_bytes,
                row_pitch: 0,
                depth_pitch: 0,
            }
            .into(),
            Cmd::Fence { value: fence }.into(),
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        rig.heap[READBACK_OFF as usize..(READBACK_OFF + rt_bytes) as usize].to_vec()
    };

    let run = |mode: CoverMode, with_followup_draw: bool| {
        let mut rig = make_cover_rig(mode);
        rig.heap = vec![0u8; 1 << 16];
        if placed_private {
            // Placed texture in a texture heap with TB2 Stores enabled creates a
            // `StorageMode::Private` render target without `PIXEL_FORMAT_VIEW` so Apple
            // Silicon lossless framebuffer compression stays enabled (exec.rs:3237-3252).
            rig.exec.set_placed_heaps(1);
            rig.exec
                .set_tbdr_spec(vmmate_gpucmd::tbdrspec::Mode::Stores);
        }

        let target_desc = Texture2DDesc {
            mip_levels: 1,
            bind_flags: BIND_RTV | BIND_SRV,
            ..tex_desc(DXGI_R8G8B8A8_UNORM, SIZE, SIZE)
        };
        let mut setup: Vec<Any<'_>> = vec![
            Cmd::CreateShader {
                id: PS_PATTERN,
                stage: ShaderStage::Pixel,
                dxbc: Data::Inline(&ps_pattern),
            }
            .into(),
        ];
        if placed_private {
            setup.push(
                Ext::CreateHeap {
                    id: HEAP_PRIV,
                    size: 1 << 20,
                    textures: true,
                }
                .into(),
            );
            setup.push(
                Ext::Place {
                    resource: RT_TARGET,
                    heap: HEAP_PRIV,
                    offset: 0,
                    size: 1 << 20,
                }
                .into(),
            );
        }
        setup.push(
            Cmd::CreateTexture2D {
                id: RT_TARGET,
                desc: target_desc,
                init: Data::None,
                row_pitch: 0,
            }
            .into(),
        );
        setup.push(
            Cmd::CreateView {
                id: RTV_TARGET,
                kind: ViewKind::RenderTarget,
                desc: rtv_desc(RT_TARGET),
            }
            .into(),
        );
        rig.exec_cmds::<Any<'_>>(&setup);
        assert_eq!(rig.take_errors(), vec![]);
        assert_eq!(rig.stats().placed_resources, u64::from(placed_private));

        let assert_target_props = |rig: &Rig| {
            let (storage, usage) = rig
                .exec
                .texture_storage_usage_for_test(RT_TARGET)
                .expect("RT_TARGET texture exists");
            assert_eq!(
                storage, expected_storage,
                "RT_TARGET storage mismatch (placed_private={placed_private})"
            );
            assert!(
                !usage.contains(TextureUsage::PIXEL_FORMAT_VIEW),
                "RT_TARGET must NOT have PIXEL_FORMAT_VIEW (usage={usage:?})"
            );
            assert!(
                !usage.contains(TextureUsage::SHADER_WRITE),
                "RT_TARGET must NOT have SHADER_WRITE (usage={usage:?})"
            );
            assert!(usage.contains(TextureUsage::RENDER_TARGET));
        };
        assert_target_props(&rig);

        // Pass 1: render a spatially-varying non-uniform pattern into RT_TARGET (not a clear).
        rig.exec_cmds::<Any<'_>>(&[
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_TARGET_BLACK),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::SetState {
                state: PipelineState {
                    vs: VS_VID,
                    ps: PS_PATTERN,
                    input_layout: 0,
                    topology: 4, // TRIANGLELIST
                    ..state()
                },
            }
            .into(),
            Cmd::SetViewports {
                viewports: List::Slice(&FULL_VP),
            }
            .into(),
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            }
            .into(),
            Cmd::EndPass.into(),
        ]);
        assert_eq!(rig.take_errors(), vec![]);

        // Pass 2: Load RT_TARGET + Clear RT2, with a proved full-screen first draw whose
        // `prepare()` is forced to fail right after `open_pass_cover()`.
        let fill_color = floats(&[1.0, 0.0, 0.0, 1.0]);
        rig.exec_cmds::<Any<'_>>(&[
            Cmd::BeginPass {
                colors: List::Slice(&LOAD_TARGET_AND_CLEAR_RT2),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::SetState {
                state: PipelineState {
                    vs: VS_VID,
                    ps: PS_SOLID,
                    input_layout: 0,
                    topology: 4, // TRIANGLELIST
                    ..state()
                },
            }
            .into(),
            Cmd::SetViewports {
                viewports: List::Slice(&FULL_VP),
            }
            .into(),
            Cmd::SetConstantBytes {
                stage: ShaderStage::Pixel,
                slot: 0,
                bytes: &fill_color,
            }
            .into(),
        ]);

        rig.exec.force_next_prepare_fail_for_test();
        rig.exec_cmds::<Any<'_>>(&[Cmd::Draw {
            vertex_count: 3,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        }
        .into()]);
        let errs = rig.take_errors();
        assert!(
            !errs.is_empty(),
            "expected injected prepare() error in mode {mode:?}"
        );

        if with_followup_draw {
            // Second draw in the SAME pass covers only the left half: must reopen with
            // Load::Load and preserve the right half's non-uniform pattern.
            let left_color = floats(&[0.0, 0.0, 1.0, 1.0]);
            rig.exec_cmds::<Any<'_>>(&[
                Cmd::SetViewports {
                    viewports: List::Slice(&HALF_VP),
                }
                .into(),
                Cmd::SetConstantBytes {
                    stage: ShaderStage::Pixel,
                    slot: 0,
                    bytes: &left_color,
                }
                .into(),
                Cmd::Draw {
                    vertex_count: 3,
                    instance_count: 1,
                    start_vertex: 0,
                    start_instance: 0,
                }
                .into(),
            ]);
        }

        rig.exec_cmds::<Any<'_>>(&[Cmd::EndPass.into()]);
        assert_eq!(rig.take_errors(), vec![]);
        assert_target_props(&rig);

        let rt_target_bytes = readback_tex(&mut rig, RT_TARGET);
        let rt2_bytes = readback_tex(&mut rig, RT2);
        (rt_target_bytes, rt2_bytes, rig.exec.tbdr_cover_stats())
    };

    // Case A: immediate readback right after the failed-prepare pass (0 draws emitted in Pass 2).
    let (priv_off_a, rt2_off_a, _) = run(CoverMode::Off, false);
    let (priv_on_a, rt2_on_a, stats_on_a) = run(CoverMode::On, false);
    let distinct_pixels: std::collections::HashSet<[u8; 4]> =
        priv_off_a.as_chunks::<4>().0.iter().copied().collect();
    assert!(
        distinct_pixels.len() > 100,
        "prior contents must be a rich non-uniform pattern (got {} distinct pixels)",
        distinct_pixels.len()
    );
    assert_eq!(
        priv_on_a, priv_off_a,
        "RT_TARGET bytes must match CoverMode::Off after rollback (0-draw pass, placed_private={placed_private})"
    );
    assert_eq!(
        rt2_on_a, rt2_off_a,
        "RT2 Load::Clear bytes must match CoverMode::Off after rollback (placed_private={placed_private})"
    );
    assert_eq!(stats_on_a.proved_passes, 0);
    assert!(
        stats_on_a.rejected[CoverReject::Other as usize] >= 1,
        "rolled-back cover open must count as CoverReject::Other (got {stats_on_a:?})"
    );

    // Case B: follow-up partial draw in the same pass reopens with Load::Load on top of the
    // preserved non-uniform pattern.
    let (priv_off_b, rt2_off_b, _) = run(CoverMode::Off, true);
    let (priv_on_b, rt2_on_b, stats_on_b) = run(CoverMode::On, true);
    assert_eq!(
        priv_on_b, priv_off_b,
        "RT_TARGET bytes must match CoverMode::Off after rollback + follow-up draw (placed_private={placed_private})"
    );
    assert_eq!(
        rt2_on_b, rt2_off_b,
        "RT2 bytes must match CoverMode::Off after rollback + follow-up draw (placed_private={placed_private})"
    );
    assert_eq!(stats_on_b.proved_passes, 0);
    assert!(stats_on_b.rejected[CoverReject::Other as usize] >= 1);
}

/// 880 M1 + 880 row 915 L1: Post-open `prepare()` failure rollback on a **Private, losslessly
/// compressed** placed render target (`StorageMode::Private`, no `PIXEL_FORMAT_VIEW`).
#[test]
fn prepare_failure_after_proof_rolls_back_and_preserves_pixels() {
    vmmate_gpulock::gpu_test_guard!();
    check_prepare_failure_rollback(true);
}

/// 880 row 921 N2: Post-open `prepare()` failure rollback on the **default non-placed**
/// single-sample colour render target allocation (`StorageMode::Shared`, no
/// `PIXEL_FORMAT_VIEW`; `exec.rs:3181-3195`).
#[test]
fn prepare_failure_after_proof_rolls_back_on_default_non_placed_rt() {
    vmmate_gpulock::gpu_test_guard!();
    check_prepare_failure_rollback(false);
}

/// RP2 H3: A tessellated first draw in a deferred G-COVER pass with a `Load::Clear` sibling
/// attachment must flush the deferred clear BEFORE running `tess_prepass` and produce pixels
/// identical to `CoverMode::Off`.
#[test]
fn tess_prepass_flushes_deferred_load_clear_before_compute() {
    vmmate_gpulock::gpu_test_guard!();

    const TVS: u32 = 130;
    const TPS: u32 = 131;
    const THS: u32 = 132;
    const TDS: u32 = 133;
    const TLAYOUT: u32 = 134;
    const TVB: u32 = 135;

    let load_fixture = |name: &str| -> Vec<u8> {
        let p = format!(
            "{}/../vmmate-dxbc/tests/tess/{name}.dxbc",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read(&p).unwrap_or_else(|e| panic!("{p}: {e}"))
    };
    let vs = load_fixture("vs_default");
    let ps = load_fixture("ps_color");
    let hs = load_fixture("hs_quad_cw");
    let ds = load_fixture("ds_quad");
    #[rustfmt::skip]
    let quad = floats(&[
        -1.0, -1.0, 0.0,
        -1.0,  1.0, 0.0,
         1.0, -1.0, 0.0,
         1.0,  1.0, 0.0,
    ]);
    static ELEMENTS_POS3: [InputElement<'static>; 1] = [InputElement {
        semantic: b"POSITION",
        semantic_index: 0,
        format: 6, // R32G32B32_FLOAT
        input_slot: 0,
        aligned_byte_offset: 0,
        per_instance: false,
        instance_step_rate: 0,
    }];
    static LOAD_RT_AND_CLEAR_RT2: [ColorAttachment; 2] = [
        ColorAttachment {
            rtv: RTV,
            load: LoadAction::Load,
            clear: [0.0; 4],
        },
        ColorAttachment {
            rtv: RTV2,
            load: LoadAction::Clear,
            clear: [0.0, 0.5, 1.0, 1.0],
        },
    ];
    static VBS_TESS: [VertexBuffer; 1] = [VertexBuffer {
        buffer: TVB,
        stride: 12,
        offset: 0,
    }];

    let run = |mode: CoverMode| {
        let mut rig = make_cover_rig(mode);
        let green = floats(&[0.0, 1.0, 0.0, 1.0]);
        let factors = floats(&[2.0, 2.0, 2.0, 2.0, 2.0, 2.0, 0.0, 0.0]);
        rig.exec_cmds::<Any<'_>>(&[
            Cmd::CreateShader {
                id: TVS,
                stage: ShaderStage::Vertex,
                dxbc: Data::Inline(&vs),
            }
            .into(),
            Cmd::CreateShader {
                id: TPS,
                stage: ShaderStage::Pixel,
                dxbc: Data::Inline(&ps),
            }
            .into(),
            Cmd::CreateShader {
                id: THS,
                stage: ShaderStage::Hull,
                dxbc: Data::Inline(&hs),
            }
            .into(),
            Cmd::CreateShader {
                id: TDS,
                stage: ShaderStage::Domain,
                dxbc: Data::Inline(&ds),
            }
            .into(),
            Cmd::CreateInputLayout {
                id: TLAYOUT,
                elements: List::Slice(&ELEMENTS_POS3),
                signature: Data::Inline(&vs),
            }
            .into(),
            Cmd::CreateBuffer {
                id: TVB,
                desc: BufferDesc {
                    size: quad.len() as u32,
                    bind_flags: 1,
                    ..Default::default()
                },
                init: Data::Inline(&quad),
            }
            .into(),
            Cmd::BeginPass {
                colors: List::Slice(&CLEAR_SENTINEL),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::EndPass.into(),
            Cmd::BeginPass {
                colors: List::Slice(&LOAD_RT_AND_CLEAR_RT2),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::SetState {
                state: PipelineState {
                    vs: TVS,
                    ps: TPS,
                    input_layout: TLAYOUT,
                    topology: 36, // 4_CONTROL_POINT_PATCHLIST
                    ..state()
                },
            }
            .into(),
            Cmd::SetViewports {
                viewports: List::Slice(&HALF_VP),
            }
            .into(),
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&VBS_TESS),
            }
            .into(),
            Cmd::SetConstantBytes {
                stage: ShaderStage::Pixel,
                slot: 0,
                bytes: &green,
            }
            .into(),
            Cmd::SetConstantBytes {
                stage: ShaderStage::Hull,
                slot: 0,
                bytes: &factors,
            }
            .into(),
            Ext::SetTessShaders { hs: THS, ds: TDS }.into(),
            Cmd::Draw {
                vertex_count: 4,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            }
            .into(),
            Cmd::EndPass.into(),
            PRESENT_RT.into(),
            Ext::CopyResource {
                dst: RT_COPY,
                src: RT2,
            }
            .into(),
            PRESENT_COPY.into(),
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let rt2_frame = rig.frames.pop().expect("RT2 frame");
        let rt_frame = rig.frames.pop().expect("RT frame");
        (rt_frame, rt2_frame, rig.exec.tbdr_cover_stats())
    };

    let (rt_off, rt2_off, _) = run(CoverMode::Off);
    let (rt_on, rt2_on, stats_on) = run(CoverMode::On);
    assert_eq!(rt_on.pixels, rt_off.pixels);
    assert_eq!(rt2_on.pixels, rt2_off.pixels);
    assert_eq!(stats_on.proved_passes, 0);
}
