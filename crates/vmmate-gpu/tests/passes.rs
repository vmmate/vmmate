//! Render-pass churn (`passes` in the executor): texture uploads inside a pass go to the
//! batch's prologue when the batch does not reference the texture yet, and a pass with
//! the same attachments and no clear continues the previous pass's encoder. Every frame
//! must be pixel-identical to the same commands with both off.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Any, Cmd, Data, Ext, List};

const BLUE: [u8; 4] = [255, 0, 0, 255];
const TEX_A: u32 = 60;
const TEX_B: u32 = 61;
const SRV_A: u32 = 62;
const SRV_B: u32 = 63;
const PS_SAMPLE: u32 = 64;
const UV_VB: u32 = 65;
const RTV_A: u32 = 66;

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

fn update(id: u32, data: &[u8]) -> Cmd<'_> {
    Cmd::UpdateSubresource {
        id,
        subresource: 0,
        dst_box: None,
        row_pitch: 0,
        depth_pitch: 0,
        data: Data::Inline(data),
    }
}

fn srv(id: u32, resource: u32) -> Cmd<'static> {
    Cmd::CreateView {
        id,
        kind: ViewKind::ShaderResource,
        desc: ViewDesc {
            resource,
            dimension: 4,
            mip: 0,
            mip_levels: 1,
            ..Default::default()
        },
    }
}

/// A scene with two 4x4 RGBA8 textures (A = 20s, B = 60s) and a sampling pixel shader.
fn sampling_rig(on: bool) -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.exec.set_pass_churn(on, on, on);
    #[rustfmt::skip]
    let verts = floats(&[
        -0.5, -0.5,  0.5, 0.5, 0.0, 1.0,
         0.0,  0.5,  0.5, 0.5, 0.0, 1.0,
         0.5, -0.5,  0.5, 0.5, 0.0, 1.0,
    ]);
    let ps = sampling_pixel_shader();
    let (a, b) = (vec![20u8; 64], vec![60u8; 64]);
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
            init: Data::Inline(&a),
        },
        Cmd::CreateTexture2D {
            id: TEX_B,
            desc,
            row_pitch: 0,
            init: Data::Inline(&b),
        },
        srv(SRV_A, TEX_A),
        srv(SRV_B, TEX_B),
        Cmd::CreateView {
            id: RTV_A,
            kind: ViewKind::RenderTarget,
            desc: rtv_desc(TEX_A),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

static VBS_UV: [VertexBuffer; 1] = [VertexBuffer {
    buffer: UV_VB,
    stride: 24,
    offset: 0,
}];

static CLEAR: [ColorAttachment; 1] = [ColorAttachment {
    rtv: RTV,
    load: LoadAction::Clear,
    clear: [0.0, 0.0, 1.0, 1.0],
}];
static LOAD: [ColorAttachment; 1] = [ColorAttachment {
    rtv: RTV,
    load: LoadAction::Load,
    clear: [0.0; 4],
}];

fn begin(clear: bool) -> Cmd<'static> {
    Cmd::BeginPass {
        colors: List::Slice(if clear { &CLEAR } else { &LOAD }),
        depth: DepthAttachment::default(),
    }
}

/// The pass state a sampling draw needs (the producer re-sends it in every pass).
fn pass_state<'a>(srvs: &'a [u32], ones: &'a [u8]) -> Vec<Cmd<'a>> {
    vec![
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
            bytes: ones,
        },
        Cmd::SetShaderResources {
            stage: ShaderStage::Pixel,
            start_slot: 0,
            views: List::Slice(srvs),
        },
    ]
}

/// Draws B on the left, uploads into A (not referenced yet: hoisted) and into B (sampled
/// already: must stay after the left draw), then draws A on the right half.
fn upload_frame(rig: &mut Rig) -> Presented {
    let ones = floats(&[1.0; 4]);
    let (left, right) = (half(0.0), half(8.0));
    let (new_a, new_b) = (vec![220u8; 64], vec![140u8; 64]);
    let (srv_a, srv_b) = ([SRV_A], [SRV_B]);
    let mut cmds = vec![begin(true)];
    cmds.extend(pass_state(&srv_b, &ones));
    cmds.extend([
        Cmd::SetViewports {
            viewports: List::Slice(&left),
        },
        DRAW,
        update(TEX_A, &new_a),
        update(TEX_B, &new_b),
        Cmd::SetShaderResources {
            stage: ShaderStage::Pixel,
            start_slot: 0,
            views: List::Slice(&srv_a),
        },
        Cmd::SetViewports {
            viewports: List::Slice(&right),
        },
        DRAW,
        Cmd::EndPass,
        PRESENT,
    ]);
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    rig.frames.pop().unwrap()
}

#[test]
fn uploads_of_unreferenced_textures_keep_the_pass_open() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = sampling_rig(true);
    let before = rig.stats();
    let f = upload_frame(&mut rig);
    assert_eq!(f.px(4, 8), [60; 4], "B before its update");
    assert_eq!(f.px(12, 8), [220; 4], "A after its (hoisted) update");
    assert_eq!(f.px(8, 1), BLUE, "the clear");
    let s = rig.stats();
    assert_eq!(s.hoisted_uploads - before.hoisted_uploads, 1, "A only");
    assert_eq!(s.blit_uploads - before.blit_uploads, 2);
    // B's upload had to end the encoder (sampled in this batch): one resumption.
    assert_eq!(s.reopen_blit - before.reopen_blit, 1);

    let mut off = sampling_rig(false);
    let before = off.stats();
    let g = upload_frame(&mut off);
    assert_eq!(f.pixels, g.pixels, "identical with the reductions off");
    let s = off.stats();
    assert_eq!(s.hoisted_uploads, 0);
    // Both blits in one blit encoder between the two halves of the pass.
    assert_eq!(s.reopen_blit - before.reopen_blit, 1);
}

/// Pass 1 clears and draws A on the left; pass 2 (Load, same target) draws B on the
/// right; with `third`, pass 3 clears again (never merged) and draws A in the middle.
fn passes_frame(rig: &mut Rig, third: bool) -> Presented {
    let ones = floats(&[1.0; 4]);
    let (left, right) = (half(0.0), half(8.0));
    let (srv_a, srv_b) = ([SRV_A], [SRV_B]);
    let mut cmds = vec![begin(true)];
    cmds.extend(pass_state(&srv_a, &ones));
    cmds.extend([
        Cmd::SetViewports {
            viewports: List::Slice(&left),
        },
        DRAW,
        Cmd::EndPass,
        begin(false),
    ]);
    cmds.extend(pass_state(&srv_b, &ones));
    cmds.extend([
        Cmd::SetViewports {
            viewports: List::Slice(&right),
        },
        DRAW,
        Cmd::EndPass,
    ]);
    if third {
        cmds.push(begin(true));
        cmds.extend(pass_state(&srv_a, &ones));
        cmds.extend([
            Cmd::SetViewports {
                viewports: List::Slice(&VIEWPORT),
            },
            DRAW,
            Cmd::EndPass,
        ]);
    }
    cmds.push(PRESENT);
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    rig.frames.pop().unwrap()
}

#[test]
fn passes_with_the_same_attachments_share_an_encoder() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = sampling_rig(true);
    let mut off = sampling_rig(false);
    let before = rig.stats();
    let f = passes_frame(&mut rig, false);
    assert_eq!(f.px(4, 8), [20; 4], "pass 1");
    assert_eq!(f.px(12, 8), [60; 4], "pass 2");
    assert_eq!(f.px(8, 1), BLUE, "the clear");
    let s = rig.stats();
    assert_eq!(s.merged_passes - before.merged_passes, 1);
    assert_eq!(s.render_encoders - before.render_encoders, 1);
    assert_eq!(f.pixels, passes_frame(&mut off, false).pixels);
    assert_eq!(off.stats().merged_passes, 0);

    // A clearing pass is never merged: its clear wipes both halves.
    let before = rig.stats();
    let f = passes_frame(&mut rig, true);
    let s = rig.stats();
    assert_eq!(s.merged_passes - before.merged_passes, 1);
    assert_eq!(s.render_encoders - before.render_encoders, 2);
    assert_eq!(f.px(2, 8), BLUE);
    assert_eq!(f.px(8, 8), [20; 4]);
    assert_eq!(f.pixels, passes_frame(&mut off, true).pixels);
}

/// An upload between two passes into a texture the first pass did not use stays out of
/// the encoder (the passes merge); one into a texture it sampled ends it (no merge).
#[test]
fn uploads_between_passes() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |on: bool, target: u32| {
        let mut rig = sampling_rig(on);
        let ones = floats(&[1.0; 4]);
        let (left, right) = (half(0.0), half(8.0));
        let (srv_a, srv_b) = ([SRV_A], [SRV_B]);
        let new = vec![180u8; 64];
        let before = rig.stats();
        let mut cmds = vec![begin(true)];
        cmds.extend(pass_state(&srv_a, &ones));
        cmds.extend([
            Cmd::SetViewports {
                viewports: List::Slice(&left),
            },
            DRAW,
            Cmd::EndPass,
            update(target, &new),
            begin(false),
        ]);
        cmds.extend(pass_state(&srv_b, &ones));
        cmds.extend([
            Cmd::SetViewports {
                viewports: List::Slice(&right),
            },
            DRAW,
            Cmd::EndPass,
            PRESENT,
        ]);
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![]);
        let s = rig.stats();
        let f = rig.frames.pop().unwrap();
        (
            f,
            s.merged_passes - before.merged_passes,
            s.hoisted_uploads - before.hoisted_uploads,
        )
    };
    let (f, merged, hoisted) = run(true, TEX_B);
    assert_eq!((f.px(4, 8), f.px(12, 8)), ([20; 4], [180; 4]));
    assert_eq!((merged, hoisted), (1, 1));
    assert_eq!(f.pixels, run(false, TEX_B).0.pixels);
    let (f, merged, hoisted) = run(true, TEX_A);
    assert_eq!((f.px(4, 8), f.px(12, 8)), ([20; 4], [60; 4]));
    assert_eq!((merged, hoisted), (0, 0));
    assert_eq!(f.pixels, run(false, TEX_A).0.pixels);
}

/// Out-of-pass clears (views not bound when cleared): the next pass's attachment clear
/// becomes its load action; a clear of a texture the pass only samples is encoded before
/// the pass; a held clear followed by anything else is encoded first.
#[test]
fn clears_fold_into_the_next_pass() {
    vmmate_gpulock::gpu_test_guard!();
    let frame = |rig: &mut Rig| {
        let ones = floats(&[1.0; 4]);
        let (left, right) = (half(0.0), half(8.0));
        let (srv_a, srv_b) = ([SRV_A], [SRV_B]);
        let before = rig.stats();
        let mut cmds = vec![
            Cmd::ClearRenderTargetView {
                rtv: RTV,
                color: [1.0, 0.0, 0.0, 1.0],
            },
            Cmd::ClearRenderTargetView {
                rtv: RTV_A,
                color: [0.0, 1.0, 0.0, 1.0],
            },
            begin(false),
        ];
        cmds.extend(pass_state(&srv_b, &ones));
        cmds.extend([
            Cmd::SetViewports {
                viewports: List::Slice(&left),
            },
            DRAW,
            Cmd::SetShaderResources {
                stage: ShaderStage::Pixel,
                start_slot: 0,
                views: List::Slice(&srv_a),
            },
            Cmd::SetViewports {
                viewports: List::Slice(&right),
            },
            DRAW,
            Cmd::EndPass,
            PRESENT,
        ]);
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![]);
        let s = rig.stats();
        let f = rig.frames.pop().unwrap();
        (
            f,
            s.folded_clears - before.folded_clears,
            s.render_encoders - before.render_encoders,
        )
    };
    let mut rig = sampling_rig(true);
    rig.exec.set_passopt(false);
    let (f, folded, encoders) = frame(&mut rig);
    assert_eq!(f.px(8, 1), [0, 0, 255, 255], "the folded clear (BGRA red)");
    assert_eq!(f.px(4, 8), [60; 4], "B");
    assert_eq!(
        f.px(12, 8),
        [0, 255, 0, 255],
        "A, cleared green before the pass"
    );
    assert_eq!((folded, encoders), (1, 2));
    // Clear sinking keeps A's clear past the pass's start; the draw that samples A then splits
    // the pass around it.
    let mut sink = sampling_rig(true);
    let (h, folded, encoders) = frame(&mut sink);
    assert_eq!(f.pixels, h.pixels);
    assert_eq!((folded, encoders), (1, 3));
    let mut off = sampling_rig(false);
    let (g, folded, encoders) = frame(&mut off);
    assert_eq!(f.pixels, g.pixels);
    assert_eq!((folded, encoders), (0, 3));

    // Held, then presented: encoded before the Present.
    rig.exec_cmds(&[
        Cmd::ClearRenderTargetView {
            rtv: RTV,
            color: [0.0, 1.0, 0.0, 1.0],
        },
        PRESENT,
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.frames.pop().unwrap().px(3, 3), [0, 255, 0, 255]);
}

/// Held clears of distinct textures of one size share one render encoder.
#[test]
fn clears_of_one_size_share_an_encoder() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |on: bool| {
        let mut rig = sampling_rig(on);
        let desc = tex_desc(DXGI_R8G8B8A8_UNORM, SIZE, SIZE);
        let mut cmds = Vec::new();
        for (t, v) in [(70, 71), (72, 73)] {
            cmds.push(Cmd::CreateTexture2D {
                id: t,
                desc,
                row_pitch: 0,
                init: Data::None,
            });
            cmds.push(Cmd::CreateView {
                id: v,
                kind: ViewKind::RenderTarget,
                desc: rtv_desc(t),
            });
        }
        rig.exec_cmds(&cmds);
        let before = rig.stats();
        let present = |texture| Cmd::Present {
            texture,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        };
        rig.exec_cmds(&[
            Cmd::ClearRenderTargetView {
                rtv: 71,
                color: [0.0, 1.0, 0.0, 1.0],
            },
            Cmd::ClearRenderTargetView {
                rtv: 73,
                color: [0.0, 0.0, 1.0, 1.0],
            },
            Cmd::ClearRenderTargetView {
                rtv: 71,
                color: [1.0, 0.0, 0.0, 1.0],
            },
            present(70),
            present(72),
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let s = rig.stats();
        let d = rig.frames.pop().unwrap();
        let c = rig.frames.pop().unwrap();
        assert_eq!(c.px(5, 5), [0, 0, 255, 255], "the later clear of 70 wins");
        assert_eq!(d.px(5, 5), [255, 0, 0, 255]);
        (
            s.render_encoders - before.render_encoders,
            s.grouped_clears - before.grouped_clears,
        )
    };
    assert_eq!(run(true), (2, 1));
    assert_eq!(run(false), (3, 0));
}

// ---------------------------------------------------------------- tile traffic (`tbdr`)

static ATTACH_A: [ColorAttachment; 1] = [ColorAttachment {
    rtv: RTV_A,
    load: LoadAction::Load,
    clear: [0.0; 4],
}];

/// A pass that draws B's 60s into A's middle (the triangle; the rest of A keeps its 20s).
fn draw_into_a(ones: &[u8]) -> Vec<Cmd<'_>> {
    static SRV: [u32; 1] = [SRV_B];
    static FULL_A: [Viewport; 1] = [Viewport {
        x: 0.0,
        y: 0.0,
        width: 4.0,
        height: 4.0,
        min_depth: 0.0,
        max_depth: 1.0,
    }];
    let mut cmds = vec![Cmd::BeginPass {
        colors: List::Slice(&ATTACH_A),
        depth: DepthAttachment::default(),
    }];
    cmds.extend(pass_state(&SRV, ones));
    cmds.extend([
        Cmd::SetViewports {
            viewports: List::Slice(&FULL_A),
        },
        DRAW,
        Cmd::EndPass,
    ]);
    cmds
}

/// A pass on the presented target that samples A over all of it.
fn show_a(ones: &[u8]) -> Vec<Cmd<'_>> {
    static SRV: [u32; 1] = [SRV_A];
    let mut cmds = vec![begin(true)];
    cmds.extend(pass_state(&SRV, ones));
    cmds.extend([
        Cmd::SetViewports {
            viewports: List::Slice(&VIEWPORT),
        },
        DRAW,
        Cmd::EndPass,
        PRESENT,
    ]);
    cmds
}

fn tbdr_rig(on: bool) -> Rig {
    let mut rig = sampling_rig(false);
    rig.exec.set_pass_churn(true, true, true);
    rig.exec.set_passopt(on);
    rig
}

/// A pass's attachment cleared right after it (an out-of-pass clear, the encoder still
/// open) is not stored; what is sampled later is the clear.
#[test]
fn a_clear_after_the_pass_skips_its_store() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |on: bool| {
        let mut rig = tbdr_rig(on);
        let ones = floats(&[1.0; 4]);
        let mut cmds = draw_into_a(&ones);
        cmds.push(Cmd::ClearRenderTargetView {
            rtv: RTV_A,
            color: [0.0, 1.0, 0.0, 1.0],
        });
        cmds.extend(show_a(&ones));
        let before = rig.stats();
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![]);
        let s = rig.stats();
        (
            rig.frames.pop().unwrap(),
            s.store_skips - before.store_skips,
        )
    };
    let (f, skips) = run(true);
    assert_eq!(skips, 1);
    assert_eq!(f.px(8, 8), [0, 255, 0, 255]);
    let (g, skips) = run(false);
    assert_eq!(skips, 0);
    assert_eq!(f.pixels, g.pixels);
}

/// A discard after the pass skips the attachment's store; a discard before a pass that
/// loads the attachment makes the load DontCare; a pass merged into the encoder after a
/// discard stores it again.
#[test]
fn discards_skip_stores_and_loads() {
    vmmate_gpulock::gpu_test_guard!();
    let ones = floats(&[1.0; 4]);
    // discard after the pass, then another target: no store
    let mut rig = tbdr_rig(true);
    let before = rig.stats();
    let mut cmds: Vec<Any<'_>> = draw_into_a(&ones).into_iter().map(Any::from).collect();
    cmds.push(Ext::Discard { id: TEX_A }.into());
    cmds.push(
        Cmd::ClearRenderTargetView {
            rtv: RTV,
            color: [0.0, 0.0, 1.0, 1.0],
        }
        .into(),
    );
    cmds.push(PRESENT.into());
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    let s = rig.stats();
    assert_eq!(s.store_skips - before.store_skips, 1);
    rig.frames.pop().unwrap();

    // discard (of the view), then a pass loading it: DontCare load
    let before = rig.stats();
    let mut cmds: Vec<Any<'_>> = vec![Ext::Discard { id: RTV_A }.into()];
    cmds.extend(draw_into_a(&ones).into_iter().map(Any::from));
    cmds.extend(show_a(&ones).into_iter().map(Any::from));
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    let s = rig.stats();
    assert_eq!(s.load_skips - before.load_skips, 1);
    rig.frames.pop().unwrap();

    // discard between two passes on A that merge: the encoder keeps its tiles and the
    // merged pass stores them (same as without the reductions)
    let run = |on: bool| {
        let mut rig = tbdr_rig(on);
        let ones = floats(&[1.0; 4]);
        let mut cmds: Vec<Any<'_>> = draw_into_a(&ones).into_iter().map(Any::from).collect();
        cmds.push(Ext::Discard { id: TEX_A }.into());
        cmds.extend(draw_into_a(&ones).into_iter().map(Any::from));
        cmds.extend(show_a(&ones).into_iter().map(Any::from));
        let before = rig.stats();
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![]);
        let s = rig.stats();
        assert_eq!(s.merged_passes - before.merged_passes, 1);
        assert_eq!(s.store_skips - before.store_skips, 0);
        rig.frames.pop().unwrap()
    };
    assert_eq!(run(true).pixels, run(false).pixels);
}

/// A pass on the presented target that samples B only.
fn show_b(ones: &[u8]) -> Vec<Cmd<'_>> {
    static SRV: [u32; 1] = [SRV_B];
    static LEFT: [Viewport; 1] = [Viewport {
        x: 0.0,
        y: 0.0,
        width: 8.0,
        height: 16.0,
        min_depth: 0.0,
        max_depth: 1.0,
    }];
    let mut cmds = vec![begin(true)];
    cmds.extend(pass_state(&SRV, ones));
    cmds.extend([
        Cmd::SetViewports {
            viewports: List::Slice(&LEFT),
        },
        DRAW,
        Cmd::EndPass,
    ]);
    cmds
}

/// An out-of-pass clear sinks past a pass that does not use its texture and folds into
/// the pass that attaches it; one whose texture a later pass samples is encoded before
/// that pass's draws.
#[test]
fn clears_sink_past_unrelated_passes() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |on: bool, sample_a_first: bool| {
        let mut rig = tbdr_rig(on);
        let ones = floats(&[1.0; 4]);
        let mut cmds = vec![Cmd::ClearRenderTargetView {
            rtv: RTV_A,
            color: [0.0, 1.0, 0.0, 1.0],
        }];
        if sample_a_first {
            // samples A: must see the clear (this frame is the one returned)
            cmds.extend(show_a(&ones));
        } else {
            cmds.extend(show_b(&ones));
        }
        cmds.extend(draw_into_a(&ones));
        cmds.extend(show_a(&ones));
        let before = rig.stats();
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![]);
        let s = rig.stats();
        (
            rig.frames.remove(0),
            s.folded_clears - before.folded_clears,
            s.clears - before.clears,
        )
    };
    let (f, folded, clears) = run(true, false);
    assert_eq!((folded, clears), (1, 0));
    let (g, folded, clears) = run(false, false);
    assert_eq!((folded, clears), (0, 1));
    assert_eq!(f.pixels, g.pixels);
    let (f, folded, clears) = run(true, true);
    assert_eq!((folded, clears), (0, 1));
    assert_eq!(f.px(8, 8), [0, 255, 0, 255], "A's clear, sampled");
    assert_eq!(f.pixels, run(false, true).0.pixels);
}

/// A held clear sinks past a buffer copy (D3D12 apps copy their per-frame buffers between
/// passes) and folds into the pass that attaches its texture; a copy out of the cleared
/// texture is encoded after the clear.
#[test]
fn clears_sink_past_unrelated_copies() {
    vmmate_gpulock::gpu_test_guard!();
    const BUF_X: u32 = 90;
    const BUF_Y: u32 = 91;
    let run = |on: bool, copy_a: bool| {
        let mut rig = tbdr_rig(on);
        let ones = floats(&[1.0; 4]);
        let bytes = [7u8; 64];
        rig.exec_cmds(&[
            Cmd::CreateBuffer {
                id: BUF_X,
                desc: BufferDesc {
                    size: 64,
                    bind_flags: 1,
                    ..Default::default()
                },
                init: Data::Inline(&bytes),
            },
            Cmd::CreateBuffer {
                id: BUF_Y,
                desc: BufferDesc {
                    size: 64,
                    bind_flags: 1,
                    ..Default::default()
                },
                init: Data::Inline(&[0u8; 64]),
            },
        ]);
        let copy: Any<'_> = if copy_a {
            // A (cleared green) -> B: B must be green when sampled
            Ext::CopyResource {
                dst: TEX_B,
                src: TEX_A,
            }
            .into()
        } else {
            Ext::CopySubresourceRegion {
                dst: BUF_Y,
                dst_subresource: 0,
                dst_x: 0,
                dst_y: 0,
                dst_z: 0,
                src: BUF_X,
                src_subresource: 0,
                src_box: None,
            }
            .into()
        };
        let mut cmds: Vec<Any<'_>> = vec![
            Cmd::ClearRenderTargetView {
                rtv: RTV_A,
                color: [0.0, 1.0, 0.0, 1.0],
            }
            .into(),
            copy,
        ];
        if copy_a {
            cmds.extend(show_b(&ones).into_iter().map(Any::from));
            cmds.push(PRESENT.into());
        } else {
            cmds.extend(draw_into_a(&ones).into_iter().map(Any::from));
            cmds.extend(show_a(&ones).into_iter().map(Any::from));
        }
        let before = rig.stats();
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![]);
        let s = rig.stats();
        (
            rig.frames.remove(0),
            s.folded_clears - before.folded_clears,
            s.clears - before.clears,
        )
    };
    let (f, folded, clears) = run(true, false);
    assert_eq!((folded, clears), (1, 0));
    assert_eq!(f.pixels, run(false, false).0.pixels);
    let (f, folded, clears) = run(true, true);
    assert_eq!((folded, clears), (0, 1));
    assert_eq!(f.px(4, 8), [0, 255, 0, 255], "B holds A's clear");
    assert_eq!(f.pixels, run(false, true).0.pixels);
}

/// S1a P4: a view discard of array slice 1, or of mip 1, while the encoder of a
/// pass on slice or mip 0 lingers keeps that pass's store (`tbdr::Discarded::covers` matches the
/// view's own level and layers, so D3D12 render-pass DISCARD accesses stay exact); a discard of
/// the pass's own view skips it.
#[test]
fn a_discard_of_another_slice_or_mip_keeps_the_store() {
    vmmate_gpulock::gpu_test_guard!();
    const ARR: u32 = 80;
    const V0: u32 = 81;
    const V1: u32 = 82;
    const OFF: u64 = 4096;
    static SRV: [u32; 1] = [SRV_B];
    static ATTACH: [ColorAttachment; 1] = [ColorAttachment {
        rtv: V0,
        load: LoadAction::Clear,
        clear: [0.0, 1.0, 0.0, 1.0],
    }];
    static FULL: [Viewport; 1] = [Viewport {
        x: 0.0,
        y: 0.0,
        width: 4.0,
        height: 4.0,
        min_depth: 0.0,
        max_depth: 1.0,
    }];
    let run = |on: bool, mips: bool, discard: u32| {
        let mut rig = tbdr_rig(on);
        rig.heap = vec![0; 1 << 16];
        let ones = floats(&[1.0; 4]);
        let view = |id: u32, i: u32| Cmd::CreateView {
            id,
            kind: ViewKind::RenderTarget,
            desc: ViewDesc {
                resource: ARR,
                dimension: if mips { 4 } else { 5 }, // TEXTURE2D, TEXTURE2DARRAY
                mip: if mips { i } else { 0 },
                mip_levels: 1,
                first_slice: if mips { 0 } else { i },
                slices: 1,
                ..Default::default()
            },
        };
        rig.exec_cmds(&[
            Cmd::CreateTexture2D {
                id: ARR,
                desc: Texture2DDesc {
                    array_size: if mips { 1 } else { 2 },
                    mip_levels: if mips { 2 } else { 1 },
                    ..tex_desc(DXGI_R8G8B8A8_UNORM, 4, 4)
                },
                row_pitch: 0,
                init: Data::None,
            },
            view(V0, 0),
            view(V1, 1),
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let before = rig.stats();
        let mut cmds = vec![Cmd::BeginPass {
            colors: List::Slice(&ATTACH),
            depth: DepthAttachment::default(),
        }];
        cmds.extend(pass_state(&SRV, &ones));
        cmds.extend([
            Cmd::SetViewports {
                viewports: List::Slice(&FULL),
            },
            DRAW,
            Cmd::EndPass,
        ]);
        let mut cmds: Vec<Any<'_>> = cmds.into_iter().map(Any::from).collect();
        cmds.push(Ext::Discard { id: discard }.into());
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![]);
        let skips = rig.stats().store_skips - before.store_skips;
        let fence = rig.p.completed_fence() + 1;
        rig.exec_cmds(&[Ext::Readback {
            resource: ARR,
            subresource: 0,
            src_box: None,
            offset: OFF,
            len: 64,
            row_pitch: 0,
            depth_pitch: 0,
        }]);
        rig.exec_cmds(&[Cmd::Fence { value: fence }]);
        assert_eq!(rig.take_errors(), vec![]);
        (rig.heap[OFF as usize..OFF as usize + 64].to_vec(), skips)
    };
    for mips in [false, true] {
        let what = if mips { "mip" } else { "slice" };
        let (got, skips) = run(true, mips, V1);
        assert_eq!(skips, 0, "a discard of {what} 1 kept the store of {what} 0");
        assert_eq!(
            &got[..4],
            &[0, 255, 0, 255],
            "{what} 0 corner keeps the clear"
        );
        let (want, _) = run(false, mips, V1);
        assert_eq!(got, want, "{what} 0 as without the reductions");
        let (_, skips) = run(true, mips, V0);
        assert_eq!(
            skips, 1,
            "a discard of the pass's own {what} skips its store"
        );
    }
}

/// SINK (`VMMATE_CLEAR_SINK_UPD`): a held clear sinks past an UpdateSubresource of another
/// texture and folds into the pass that attaches its texture (Valley: a lighting buffer's
/// clear went out as its own encoder because of a texture upload); an upload into the
/// cleared texture itself still encodes the clear first.
#[test]
fn clears_sink_past_uploads_into_other_textures() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |on: bool, into: u32| {
        let mut rig = tbdr_rig(on);
        let ones = floats(&[1.0; 4]);
        let data = vec![140u8; 64];
        let mut cmds = vec![
            Cmd::ClearRenderTargetView {
                rtv: RTV_A,
                color: [0.0, 1.0, 0.0, 1.0],
            },
            update(into, &data),
        ];
        cmds.extend(draw_into_a(&ones));
        cmds.extend(show_a(&ones));
        let before = rig.stats();
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![]);
        let s = rig.stats();
        (
            rig.frames.remove(0),
            s.folded_clears - before.folded_clears,
            s.clears - before.clears,
        )
    };
    let (f, folded, clears) = run(true, TEX_B);
    assert_eq!((folded, clears), (1, 0), "the clear folds past B's upload");
    let (g, folded, clears) = run(false, TEX_B);
    assert_eq!((folded, clears), (0, 1));
    assert_eq!(f.pixels, g.pixels);
    let (f, folded, clears) = run(true, TEX_A);
    assert_eq!(
        (folded, clears),
        (0, 1),
        "an upload into A encodes A's clear first"
    );
    assert_eq!(f.pixels, run(false, TEX_A).0.pixels);
}
